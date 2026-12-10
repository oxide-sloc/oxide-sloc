# oxide-sloc Jenkins discovery

Opt-in, organization-neutral tooling that discovers repositories in a Bitbucket
project, GitHub org, or GitLab group and keeps a small, managed Jenkins trigger
job per repository/branch. Each managed job only invokes the **central**
`oxide-sloc` scan job (the root `Jenkinsfile`); it never obtains or runs the
scanner itself. This gives one upgrade point, one security boundary for scan
options, and consistent reports.

> This feature is isolated under `ci/jenkins/discovery/` and changes nothing
> about the central job's default behavior. See the operator guide in
> [`docs/jenkins-discovery.md`](../../../docs/jenkins-discovery.md).

## Flow

```
Bitbucket / GitHub / GitLab REST API
        │
        ▼
discover_{bitbucket,github,gitlab}.py ─▶ normalized inventory.json ─▶ seed-discovery.groovy
                                                              │ (Job DSL)
                                                              ▼
                                          managed trigger jobs under a folder
push webhook (any provider) ──▶ dispatch_event.py ──▶ build the matching managed job
                                                              │
                                                              ▼
                                       central `oxide-sloc` job → artifacts
```

## Files

| File | Role |
|---|---|
| `inventory.py` | Normalized, secret-free entry schema + job-name/branch/filter helpers; deterministic dump/load. |
| `discover_bitbucket.py` | Bitbucket Server/DC + Cloud pagination clients (stdlib only); emits the inventory. `--offline-inventory` re-normalizes a transferred file with no HTTP. |
| `discover_github.py` | GitHub.com + Enterprise pagination client; `repo_id` = numeric repository id. Same CLI + offline path. |
| `discover_gitlab.py` | GitLab.com + self-managed pagination client; `repo_id` = numeric project id. Same CLI + offline path. |
| `seed-discovery.groovy` | Job DSL seed: creates/updates folder-bounded managed jobs; fails closed on limits; `DRY_RUN`. |
| `job-template.groovy` | Renders one managed job that invokes the central scan; disabled-not-deleted lifecycle. |
| `dispatch_event.py` | Verifies + normalizes a Bitbucket/GitHub/GitLab push webhook and resolves it against the **approved** inventory (SHA-pinned). |
| `Jenkinsfile.discovery` | `DISCOVER` and `DISPATCH` control pipeline (`PROVIDER` = bitbucket-server/cloud, github, gitlab). |
| `fixtures/` | Checked-in REST + webhook payloads (all providers) for offline tests. |
| `tests/` | `make jenkins-tests` guard suites (no network, no pip). |

## Running the tests

```bash
make jenkins-tests        # runs these alongside the other Jenkins guard suites
# or individually:
python3 ci/jenkins/discovery/tests/test_discover_bitbucket.py
python3 ci/jenkins/discovery/tests/test_discover_github.py
python3 ci/jenkins/discovery/tests/test_discover_gitlab.py
python3 ci/jenkins/discovery/tests/test_job_template_guards.py
python3 ci/jenkins/discovery/tests/test_dispatch_event.py
```

## Durable approved inventory (DISCOVER → DISPATCH)

`DISCOVER` and `DISPATCH` generally run as **separate builds in separate
workspaces**, so a dispatch build cannot assume the discover build's
`inventory.json` is present. Set **`APPROVED_INVENTORY`** to a path that outlives
a single workspace (controller-side or shared-agent storage):

- `DISCOVER` writes the validated, normalized inventory there via
  `inventory.py --persist <inventory.json> --approved-out <APPROVED_INVENTORY>`.
  The schema is **re-validated on write**, so a malformed or secret-bearing
  document fails `DISCOVER` loudly instead of silently becoming "approved".
- `DISPATCH` resolves the inventory to trust in priority order:
  `OFFLINE_INVENTORY` (air-gap transfer) → `APPROVED_INVENTORY` (durable store) →
  the per-workspace `inventory.json` (single-workspace/demo only).

Every webhook is still resolved **only** against approved inventory entries by
immutable `repo_id` + `branch`; a clone URL or job name in the payload is never
trusted. The offline/air-gap path is a first-class input (a transferred,
hash-recorded inventory JSON requires no controller contact).

## Managed-job parameters (least trust)

The dispatcher passes **only** the SHA-pinned `SCAN_REF` to the managed job. The
managed job stores its own trusted clone URL and credential **id** (written by
the seed from the approved inventory) and forwards those to the central scanner.
Neither the clone URL nor the credential id can be influenced by a webhook.

## Webhook secret binding (`WEBHOOK_CREDENTIAL_ID`)

`DISPATCH` binds the webhook secret from a Jenkins **Secret text** credential only
when `WEBHOOK_CREDENTIAL_ID` is set; the secret is injected into the dispatcher's
`WEBHOOK_SECRET` env for HMAC/token verification and never appears in `argv`.
Leaving it **blank is a deliberate no-secret mode**: `dispatch_event.py` treats an
empty secret as "verification disabled". Only do that on a trusted, isolated test
controller — set it on anything reachable by untrusted senders.

## Durable duplicate-delivery state (`DISPATCH_STATE_DIR`)

Duplicate deliveries are collapsed by a per-`(repo_id, SHA)` marker file. Point
`DISPATCH_STATE_DIR` at a durable directory so suppression holds **across
independent dispatch builds**; left blank, markers live in the per-workspace
`.discovery-state` and only suppress within one build.

## Plain-Jenkins startup

`Jenkinsfile.discovery` carries **no `@Library(...)` annotation** — the helpers
are loaded by path from the checked-out workspace. The pipeline therefore starts
on a controller with no globally-configured Shared Library.

## Security model (summary)

- A generated job carries only non-secret metadata (clone URL, Jenkins
  credential **id**, branch, policy revision) — never a token, key, or
  TLS-bypass flag. Discovery credentials come from Jenkins credentials and the
  provider token environment at request time only (`BITBUCKET_USER`/
  `BITBUCKET_TOKEN`, `GITHUB_TOKEN`, or `GITLAB_TOKEN`).
- The dispatcher treats the webhook as hostile: the pushed branch/SHA are read
  from the payload, but the clone URL, credential id, and job to build are
  looked up in the approved inventory by immutable `repo_id` + `branch`. A
  forged or spoofed event cannot scan an arbitrary URL or build an arbitrary
  job. Only `main`, `develop`, and `release/*` are dispatched; everything else
  is ignored without failing the endpoint.
