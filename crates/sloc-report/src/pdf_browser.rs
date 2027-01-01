// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026-2027 Nima Shafie <nimzshafie@gmail.com>

//! Browser-backed PDF export: headless-Chromium rendering over the Chrome
//! DevTools Protocol, with a `wkhtmltopdf` fallback. Both paths spawn an
//! external browser / binary and so cannot run in headless CI; this module is
//! therefore excluded from the coverage denominator (see `.github/codecov.yml`).
//! Browser discovery and the pure-Rust PDF renderer stay in `lib.rs`, where they
//! are unit-tested.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::{discover_browser, file_url, which_in_path};

/// Launch a headless Chromium browser.
/// When `no_sandbox` is true (set via `SLOC_BROWSER_NOSANDBOX=1`) the browser
/// runs without the namespace sandbox — required in containers that drop `SYS_ADMIN`.
/// Otherwise the sandbox is always enabled with no automatic fallback, so failures
/// surface as clear errors rather than silently removing a security boundary.
fn launch_cdp_browser(
    browser_path: std::path::PathBuf,
    no_sandbox: bool,
) -> Result<headless_chrome::Browser> {
    use headless_chrome::{Browser, LaunchOptions};

    if no_sandbox {
        return Browser::new(LaunchOptions {
            headless: true,
            path: Some(browser_path),
            window_size: Some((1122, 794)),
            sandbox: false,
            ..Default::default()
        })
        .context("failed to launch browser via CDP (no-sandbox)");
    }

    // Sandboxed only — no automatic fallback to --no-sandbox.
    // If this fails in a container, set SLOC_BROWSER_NOSANDBOX=1 to opt in explicitly.
    Browser::new(LaunchOptions {
        headless: true,
        path: Some(browser_path),
        window_size: Some((1122, 794)),
        sandbox: true,
        ..Default::default()
    })
    .map_err(|e| {
        anyhow::anyhow!(
            "Browser launch failed with sandbox enabled: {e:#}\n\
             If running in a container without user namespaces (e.g. Docker with cap_drop:ALL), \
             set SLOC_BROWSER_NOSANDBOX=1 to opt into --no-sandbox mode."
        )
    })
}

/// If a JS chart error was recorded on the page, print it to stderr.
fn report_chart_error_if_any(tab: &headless_chrome::Tab) {
    let Ok(e) = tab.evaluate("window.oxSlocChartError||''", false) else {
        return;
    };
    let Some(serde_json::Value::String(msg)) = e.value else {
        return;
    };
    if !msg.is_empty() {
        eprintln!("[oxide-sloc][pdf] chart JS error (charts may be missing): {msg}");
    }
}

/// Poll `window.oxSlocChartsReady` for up to 15 s so Chart.js canvases finish rendering.
fn wait_for_charts_ready(tab: &headless_chrome::Tab) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    let mut last_cdp_err: Option<String> = None;
    loop {
        match tab.evaluate("!!window.oxSlocChartsReady", false) {
            Ok(r) => {
                last_cdp_err = None;
                if matches!(r.value, Some(serde_json::Value::Bool(true))) {
                    report_chart_error_if_any(tab);
                    return;
                }
            }
            Err(e) => {
                let msg = format!("{e:#}");
                if last_cdp_err.as_deref() != Some(&msg) {
                    eprintln!("[oxide-sloc][pdf] CDP evaluate error (will retry): {msg}");
                    last_cdp_err = Some(msg);
                }
            }
        }
        if std::time::Instant::now() >= deadline {
            report_chart_error_if_any(tab);
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
}

/// Read the `.report-id-banner` text from the loaded page, if present and non-empty.
fn extract_banner_text(tab: &headless_chrome::Tab) -> Option<String> {
    let result = tab
        .evaluate(
            "(function(){\
               var el=document.querySelector('.report-id-banner');\
               return el?el.textContent.trim():null;\
             })()",
            false,
        )
        .ok()?;
    match result.value? {
        serde_json::Value::String(s) if !s.is_empty() => Some(s),
        _ => None,
    }
}

/// Read the `innerHTML` of an optional `#<id>` element supplied by the document to act as
/// a Chrome print header/footer template. Chrome renders these in the page margin on every
/// printed page (including a short final page), which in-flow or `position:fixed` markup
/// cannot do reliably. Returns `None` when the element is absent or empty.
fn extract_pdf_template(tab: &headless_chrome::Tab, id: &str) -> Option<String> {
    // `id` is always a hard-coded constant below — no script-injection surface.
    let js = format!(
        "(function(){{var el=document.getElementById('{id}');return el?el.innerHTML:null;}})()"
    );
    let result = tab.evaluate(&js, false).ok()?;
    match result.value? {
        serde_json::Value::String(s) if !s.trim().is_empty() => Some(s),
        _ => None,
    }
}

/// Use Chrome `DevTools` Protocol to render `html_path` as a PDF at `output_path`.
///
/// Launches a headless Chromium-based browser at A4-landscape viewport (1122 × 794 px),
/// waits up to 15 s for all Chart.js canvases to signal readiness via
/// `window.oxSlocChartsReady`, then captures the page using `Page.printToPDF` via CDP.
pub(crate) fn write_pdf_via_cdp(html_path: &Path, output_path: &Path) -> Result<()> {
    use headless_chrome::types::PrintToPdfOptions;

    let browser_path = discover_browser().context(
        "no supported Chromium-based browser found; \
         set SLOC_BROWSER/BROWSER or install Chrome, Chromium, Edge, Brave, Vivaldi, or Opera",
    )?;
    eprintln!("[oxide-sloc][pdf] browser = {}", browser_path.display());

    let no_sandbox = std::env::var("SLOC_BROWSER_NOSANDBOX").as_deref() == Ok("1");
    if no_sandbox {
        eprintln!("[oxide-sloc][pdf] --no-sandbox enabled via SLOC_BROWSER_NOSANDBOX=1");
    }

    let browser = launch_cdp_browser(browser_path, no_sandbox)?;
    let tab = browser.new_tab().context("failed to open browser tab")?;
    // Raise the per-call CDP timeout well above the 20 s default. On a loaded host
    // (e.g. the user's own Chromium already eating several GB) just launching a second
    // headless instance and navigating a trivial page can take 15-30 s; the old default
    // made navigation/print time out and fall back to wkhtmltopdf, failing the export.
    tab.set_default_timeout(std::time::Duration::from_secs(90));

    let html_for_url = PathBuf::from(
        html_path
            .to_string_lossy()
            .trim_start_matches(r"\\?\")
            .to_string(),
    );
    let url = file_url(&html_for_url);
    eprintln!("[oxide-sloc][pdf] url = {url}");

    tab.navigate_to(&url)
        .context("failed to navigate browser to HTML file")?;
    tab.wait_until_navigated()
        .context("browser navigation did not complete")?;

    wait_for_charts_ready(&tab);

    // Resolve the per-page header/footer chrome (banner or per-document native templates)
    // and the margins those require. Kept in a helper so this function stays flat.
    let chrome = build_pdf_chrome(&tab);

    let pdf_bytes = tab
        .print_to_pdf(Some(PrintToPdfOptions {
            landscape: Some(true),
            print_background: Some(true),
            scale: Some(0.97),
            paper_width: Some(11.69), // A4 landscape width (inches)
            paper_height: Some(8.27), // A4 landscape height (inches)
            margin_top: Some(chrome.margin_top),
            margin_bottom: Some(chrome.margin_bottom),
            margin_left: Some(0.0),
            margin_right: Some(0.0),
            prefer_css_page_size: Some(false),
            display_header_footer: if chrome.display_header_footer {
                Some(true)
            } else {
                None
            },
            header_template: chrome.header_template,
            footer_template: chrome.footer_template,
            ..Default::default()
        }))
        .context("browser failed to generate PDF")?;

    fs::write(output_path, &pdf_bytes)
        .with_context(|| format!("failed to write PDF to {}", output_path.display()))?;

    eprintln!("[oxide-sloc][pdf] wrote {} bytes", pdf_bytes.len());
    Ok(())
}

/// Resolved per-page print chrome for the CDP PDF export.
struct PdfChrome {
    header_template: Option<String>,
    footer_template: Option<String>,
    display_header_footer: bool,
    margin_top: f64,
    margin_bottom: f64,
}

/// HTML template for a centred identification banner rendered in the PDF page margin.
/// The template renders in the margin area, so `font-size` must be set explicitly.
fn pdf_banner_template(text: &str) -> String {
    let escaped = text
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;");
    format!(
        r#"<div style="font-size:10px;width:100%;text-align:center;\
color:#fff;background:#b35428;padding:5px 0;\
font-family:sans-serif;font-weight:700;letter-spacing:0.05em;\
-webkit-print-color-adjust:exact;print-color-adjust:exact;">{escaped}</div>"#
    )
}

/// Reserve top/bottom margins only on the side(s) that actually carry chrome. A banner keeps
/// its historical top/bottom reserve.
const fn pdf_margins(
    has_banner: bool,
    has_native_header: bool,
    has_native_footer: bool,
) -> (f64, f64) {
    let top = if has_banner {
        0.35
    } else if has_native_header {
        0.55
    } else {
        0.0
    };
    let bottom = if has_banner {
        0.25
    } else if has_native_footer {
        0.42
    } else {
        0.0
    };
    (top, bottom)
}

/// Choose the Chrome header/footer templates. A banner wins; otherwise per-document native
/// chrome is used. Chrome prints both a header and footer template whenever they are supplied,
/// so an empty `<span>` suppresses default chrome on the unused side.
fn pdf_header_footer_templates(
    banner_text: Option<&str>,
    native_header: Option<String>,
    native_footer: Option<String>,
) -> (Option<String>, Option<String>) {
    if let Some(t) = banner_text {
        let tmpl = pdf_banner_template(t);
        return (Some(tmpl.clone()), Some(tmpl));
    }
    if native_header.is_some() || native_footer.is_some() {
        let empty = || "<span></span>".to_string();
        return (
            Some(native_header.unwrap_or_else(empty)),
            Some(native_footer.unwrap_or_else(empty)),
        );
    }
    (None, None)
}

/// Determine the header/footer templates and reserved margins for the PDF.
///
/// Priority: a report identification banner (set in step 3 of the scan configuration as
/// `report_header_footer`) wins; otherwise per-document hidden `#pdf-native-header` /
/// `#pdf-native-footer` elements are used (the Scan Delta report uses these for its per-page
/// footer bar).
fn build_pdf_chrome(tab: &headless_chrome::Tab) -> PdfChrome {
    let banner_text = extract_banner_text(tab);
    if let Some(ref t) = banner_text {
        eprintln!("[oxide-sloc][pdf] report banner detected: {t}");
    }
    let has_banner = banner_text.is_some();

    let native_header = if has_banner {
        None
    } else {
        extract_pdf_template(tab, "pdf-native-header")
    };
    let native_footer = if has_banner {
        None
    } else {
        extract_pdf_template(tab, "pdf-native-footer")
    };
    let has_native_header = native_header.is_some();
    let has_native_footer = native_footer.is_some();

    let (header_template, footer_template) =
        pdf_header_footer_templates(banner_text.as_deref(), native_header, native_footer);
    let (margin_top, margin_bottom) = pdf_margins(has_banner, has_native_header, has_native_footer);

    PdfChrome {
        header_template,
        footer_template,
        display_header_footer: has_banner || has_native_header || has_native_footer,
        margin_top,
        margin_bottom,
    }
}

/// Locate the `wkhtmltopdf` binary on Linux and Windows.
///
/// Search order:
/// 1. `wkhtmltopdf` / `wkhtmltopdf.exe` anywhere in `$PATH` (covers Linux packages and
///    Windows installs that add the bin dir to the system PATH).
/// 2. Windows-only: standard MSI install locations under `Program Files` and
///    `Program Files (x86)`.
/// 3. Linux-only: absolute paths that package managers commonly use but that may not be
///    on the service account's `$PATH`.
fn discover_wkhtmltopdf() -> Option<PathBuf> {
    if let Some(p) = which_in_path("wkhtmltopdf") {
        return Some(p);
    }

    #[cfg(windows)]
    {
        for var in ["ProgramFiles", "ProgramFiles(x86)"] {
            if let Ok(base) = std::env::var(var) {
                let candidate = PathBuf::from(base)
                    .join("wkhtmltopdf")
                    .join("bin")
                    .join("wkhtmltopdf.exe");
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }

    #[cfg(not(windows))]
    for p in [
        "/usr/bin/wkhtmltopdf",
        "/usr/local/bin/wkhtmltopdf",
        "/opt/wkhtmltopdf/bin/wkhtmltopdf",
        "/snap/bin/wkhtmltopdf",
    ] {
        let candidate = PathBuf::from(p);
        if candidate.is_file() {
            return Some(candidate);
        }
    }

    None
}

/// Generate a PDF using `wkhtmltopdf` when no Chromium-based browser is available.
///
/// Works on both Linux and Windows:
/// - Linux: install via `dnf install wkhtmltopdf` (RHEL/CentOS) or `apt install wkhtmltopdf`
/// - Windows: install the MSI from <https://wkhtmltopdf.org/downloads.html>; the installer
///   adds `wkhtmltopdf.exe` to `Program Files\wkhtmltopdf\bin\` which is checked automatically.
pub(crate) fn write_pdf_via_wkhtmltopdf(html_path: &Path, pdf_path: &Path) -> Result<()> {
    eprintln!("[oxide-sloc][pdf] trying wkhtmltopdf fallback");

    let exe = discover_wkhtmltopdf().context(
        "wkhtmltopdf not found. \
         Linux: install via 'dnf install wkhtmltopdf' or 'apt install wkhtmltopdf'. \
         Windows: install the MSI from https://wkhtmltopdf.org/downloads.html. \
         Alternatively, set SLOC_BROWSER to a Chromium-based browser executable.",
    )?;
    eprintln!("[oxide-sloc][pdf] wkhtmltopdf = {}", exe.display());

    // Strip the extended-length prefix on Windows (\\?\) so wkhtmltopdf can parse the path.
    let html_normalized = PathBuf::from(
        html_path
            .to_string_lossy()
            .trim_start_matches(r"\\?\")
            .to_string(),
    );
    // file_url() handles Windows drive letters (C:\ → /C:/) and encodes special chars.
    let html_url = file_url(&html_normalized);
    eprintln!("[oxide-sloc][pdf] wkhtmltopdf url = {html_url}");

    let pdf_str = pdf_path
        .to_str()
        .context("PDF output path contains non-UTF-8 characters")?;

    let output = std::process::Command::new(&exe)
        .args([
            // Block the rendered document from reading arbitrary local files
            // (e.g. an injected `file:///proc/self/environ`). The input document
            // itself still loads; only its sub-resource file access is denied.
            // Legitimate reports are self-contained, so this never regresses them.
            "--disable-local-file-access",
            "--enable-javascript",
            "--javascript-delay",
            "2000",
            "--quiet",
            "--orientation",
            "Landscape",
            "--page-size",
            "A4",
            "--margin-top",
            "9",
            "--margin-bottom",
            "9",
            "--margin-left",
            "13",
            "--margin-right",
            "13",
            "--print-media-type",
            &html_url,
            pdf_str,
        ])
        .output()
        .with_context(|| format!("failed to launch wkhtmltopdf at {}", exe.display()))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("wkhtmltopdf exited with {}: {stderr}", output.status);
    }

    if !pdf_path.exists() {
        anyhow::bail!(
            "wkhtmltopdf exited successfully but {} was not created",
            pdf_path.display()
        );
    }

    eprintln!("[oxide-sloc][pdf] wkhtmltopdf wrote {}", pdf_path.display());
    Ok(())
}
