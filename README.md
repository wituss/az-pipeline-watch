# az-pipeline-watch

A Rust CLI for monitoring Azure DevOps YAML pipeline runs and submitting
environment/check approvals using your existing Azure CLI credentials.

The watcher does not create new builds, approve `ManualValidation` tasks or classic
releases, or bypass checks and permissions. Explicitly enabled stage retries
restart stages within the existing build.

## Requirements

- Linux, Windows, or macOS. Interactive controls use `crossterm`; no `stty`
  executable is required.
- Azure CLI with the Azure DevOps extension and an authenticated account with
  access to the build. Approvals require the appropriate Azure DevOps permissions.
- Stable Rust and a C linker if building from source.

```bash
az extension add --name azure-devops
az login
```

## Install

Download a Linux x86_64, Windows x86_64, or macOS Apple Silicon (arm64) archive
from [Releases](https://github.com/wituss/az-pipeline-watch/releases),
extract it, and place the executable on your `PATH`. Each archive includes a
separate SHA-256 checksum file.

Alternatively, build and install from source:

```bash
git clone https://github.com/wituss/az-pipeline-watch.git
cd az-pipeline-watch
cargo install --path . --locked
```

## Usage

Always quote build URLs, especially when they contain `&`.

### Monitor a run

```bash
az-pipeline-watch 'https://dev.azure.com/ORG/PROJECT/_build/results?buildId=123'
```

Supplying a URL without approval or retry flags is read-only. Status refreshes every
30 seconds in place in an interactive terminal; redirected output is plain text.
Initial data loading shows `Loading metadata pipeline...` with a rotating ASCII
indicator, including before stage selection or retry confirmation and in
`--once`/`--list-stages` modes. The indicator clears before the prompt or result
and does not return on subsequent monitor refreshes. Redirected output contains
one plain loading line without animation or terminal escape sequences.
The status shows watcher uptime, time until the next refresh, and pipeline
duration from Azure DevOps start/finish timestamps. Timers update live both
between and during refreshes in a terminal, without extra API calls.
During a refresh, `Next refresh: now` is shown and pipeline duration uses the
last received timestamps; before the first response, pipeline duration is `-`.
Redirected output includes a
snapshot per poll. Pipeline duration is `-` when the required timestamps are
unavailable (for example, before the run starts).
The stage selector and status output also show the pipeline name, run number,
source change title, triggering repository, and source commit author.
Stages use aligned `Stage | Status | Name | Approvals` columns with headers and
vertical separators in the monitor, listing, and selector. Each column is sized
to its contents consistently across rows. Known approval IDs and statuses appear
in the corresponding stage's last cell, including multiple approvals.
Unread approvals are marked `Not loaded`; absent approval records do not mean
approval is not required. The table uses only data already fetched by each mode,
without extra API calls. Retried stages show only their latest attempt next to
the stage ID, for example `Stage_qa #3`. First attempts have no suffix.
The monitoring view separates metadata, timers, and stages/approvals into
`Pipeline info`, `Timers`, and `Stages & approvals` frames, fitted to the terminal
using one shared width based on the visible content, capped by the window width.
Long lines and oversized section titles wrap without truncation. Table cells
wrap independently, keeping column separators aligned; very narrow windows use
labeled vertical fields instead of columns. The monitor
and stage selector reflow on window resize without fetching data again or losing
selection. Redirected output uses the same content-based layout with a 100-column
limit. Timers appear below the metadata.
The title comes from the CI trigger message or the source commit's first message
line; repository IDs are used when names are absent, as with GitHub builds.
Source commit metadata is read using `az rest` with the existing Azure CLI login.
Missing metadata is displayed as `-`.

While monitoring, including during a refresh:

| Key | Action |
| --- | --- |
| `r` | Refresh immediately when idle; ignored during an active refresh |
| `+` or `=` | Decrease the interval by 5 seconds, down to 1 second |
| `-` | Increase the interval by 5 seconds, up to 3,600 seconds |
| `Ctrl-C` | Request monitoring to stop |

While monitoring, press Esc twice within one second or Ctrl-C once to exit.
A single Esc does not stop monitoring; any other key resets the double-Esc sequence.
`q` still asks for confirmation. In the stage selector, `Esc`, `q`, and `Ctrl-C`
ask before exiting. Press `y` to exit; `n`, Enter, or Esc resumes the current view.
Non-interactive termination, errors, and completed runs do not prompt.
Only one refresh runs at a time. The next interval starts when the current
refresh finishes; `+`/`-` during a refresh change that next interval.
Exit requests respond immediately in the UI, but wait for the current Azure CLI
call and verification of any submitted approval to finish. No further polling
or approval/retry writes are started after stopping, and failed or uncertain writes are
never retried automatically. The `q` confirmation keeps timers running.

```bash
# Inspect stages and existing approval status without submitting votes.
az-pipeline-watch 'BUILD_URL' --list-stages

# Read status once.
az-pipeline-watch 'BUILD_URL' --once

# Poll every 10 seconds.
az-pipeline-watch 'BUILD_URL' --interval 10
```

Replace `BUILD_URL` with the full Azure DevOps build results URL.

### Interactive stage selection

Start without a URL:

```bash
az-pipeline-watch
```

Enter the build URL, then use Up/Down to navigate, Space to select stages,
and Enter to continue. Type `approve` to confirm; `q` or Escape cancels selection.
If you enter anything other than `approve`, the watcher asks whether to exit.
Answer `yes` to cancel or `no` (the default) to retry confirmation.
Stages may be selected before their approvals become available. In addition to
in-progress builds, the selector accepts `notStarted` builds, including manually
retried runs. A resumed stage with an active checkpoint and actionable approval
can be approved even while the overall build remains `notStarted`; an ordinary
queued build cannot be approved merely because it has this status.
Completed builds with approval timeouts can be selected when stage retries are
enabled and separately confirmed.

To skip typing `approve` while still selecting stages manually:

```bash
az-pipeline-watch --autoapprove
```

Pressing Enter with a nonempty selection authorizes approvals for only those
selected stages, potentially including production. This flag is only available
without a URL and cannot be combined with `--approve-all`, `--approve-through`,
or `--list-stages`. `--dry-run` still prevents writes.

After confirmation, this mode monitors the run and submits approvals as they
become available for the selected stages. Use `--once` to check only once or
`--dry-run` to preview without submitting approvals.

### Approve through a stage

Preview first:

```bash
az-pipeline-watch 'BUILD_URL' --approve-through Stage_uat --dry-run --once
```

Then submit approvals and continue monitoring:

```bash
az-pipeline-watch 'BUILD_URL' --approve-through Stage_uat
```

The stage ID must match exactly. All stages in timeline order through that stage
are included, not just its dependencies. Parallel stages ordered before the
target may therefore also be approved. Later stages are not approved, but the
watcher continues monitoring the run.

**Approval flags authorize writes without an additional confirmation prompt.**
`--once` still submits approvals unless paired with `--dry-run`.

To preview every available approval, potentially including production:

```bash
az-pipeline-watch 'BUILD_URL' --approve-all --dry-run --once
```

Remove `--dry-run` only if you intend to approve that entire scope.

Use `--request-timeout SECONDS` to change the timeout for individual Azure CLI
calls (default: 120 seconds). Run `az-pipeline-watch --help` for all options.

### Retry stages after approval timeouts

Retry is a separate authorization from approving environments/checks.
`--retry-approval-timeouts` permits retries of **all stages with their own timed-out
approval, including production**, regardless of the approval selection or
`--approve-through` boundary. It does not authorize any approval votes.

```bash
# Preview all eligible retries without writing anything.
az-pipeline-watch 'BUILD_URL' --retry-approval-timeouts --dry-run --once

# Retry timed-out stages and monitor, without approving them.
az-pipeline-watch 'BUILD_URL' --retry-approval-timeouts

# Retry all timed-out stages, but only approve through Stage_uat.
az-pipeline-watch 'BUILD_URL' --retry-approval-timeouts --approve-through Stage_uat

# Allow at most two retries per stage in this watcher session (default: one).
az-pipeline-watch 'BUILD_URL' --retry-approval-timeouts --max-stage-retries 2

# Interactive mode: separate retry authorization and approval selection.
az-pipeline-watch --retry-approval-timeouts
```

In interactive mode, type `retry` at the separate retry prompt. This authorizes
current and future approval-timeout retries in the session up to the configured
limit, including production. `--autoapprove` does not skip this prompt. Declining
retry still permits handling a run already resumed manually.

Timeouts are identified from Azure's `timedOut` approval status linked to a
completed stage's current attempt, not from the overall build result. A build
marked `completed/succeeded` can still have skipped stages with timed-out
approvals. Rejected/canceled approvals, canceled builds, ordinary task failures,
other check failures and skipped stages without their own approval timeout do
not qualify.

The watcher rechecks each candidate before retrying and refreshes the timeline
between retries, since an upstream retry may already restart downstream stages.
It does not force all previously completed jobs to rerun. After submitting retry,
it confirms a newer stage attempt with bounded read-only polling using the
`--request-timeout` window. A failed, uncertain or unconfirmed write stops the
watcher and is **never automatically resent**. Inspect Azure DevOps before
restarting the watcher after such an error.

Limits are per process/session, not persisted across restarts. A repeated timeout
after the limit is exhausted exits with an error even if the build result is
`succeeded`. `--once` can submit retries and verify their new attempts, but does
not wait for new approvals to appear. `--dry-run` prevents both retry and approval
writes. `--list-stages` remains read-only and conflicts with retry flags.

## Development and releases

```bash
cargo fmt --check
cargo test --locked --release
cargo build --locked --release
python3 tests/terminal_integration.py target/release/az-pipeline-watch
```

Terminal integration tests run on all three platforms using POSIX PTY on Linux
and macOS, or ConPTY through `pywinpty` on Windows, with a local Azure CLI double.
On Windows, install the test dependencies with
`python -m pip install -r tests/requirements.txt` before running the tests.
They do not contact Azure or submit real approvals.
They cover selection, delayed approval availability, confirmation, dry-run,
cancellation, API errors, keyboard controls, and terminal restoration.

Pushes to `master` trigger GitHub Actions. The workflow increments the highest
stable version found in `Cargo.toml` or Git tags by one patch, updates the
manifest and lockfile, checks formatting, runs tests, and builds the binary.
Builds and tests run on Linux x86_64, Windows x86_64, and macOS arm64.
Only after all platforms succeed does it commit the version bump, push a
`vX.Y.Z` tag, and publish a GitHub Release with archives and checksums for
all three platforms. Windows binaries are packaged as ZIP files; Linux and
macOS binaries use tar.gz archives.
