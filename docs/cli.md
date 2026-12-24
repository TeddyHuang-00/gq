# CLI reference

```text
gq [GLOBAL OPTIONS] [COMMAND]
```

Without a command, `gq` shows the cards and the jobs, like `gq list` and `gq status` together.

## Command tree

```mermaid
flowchart TD
    GQ["gq"] --> RUN["gq run [OPTIONS] [COMMAND]..."]
    GQ --> ADD["gq add [OPTIONS] COMMAND..."]
    GQ --> STATUS["gq status [OPTIONS] [JOB]..."]
    GQ --> LOG["gq log [OPTIONS] [JOB]"]
    GQ --> CANCEL["gq cancel [OPTIONS] JOB..."]
    GQ --> WAIT["gq wait [JOB]..."]
    GQ --> RETRY["gq retry [OPTIONS] JOB..."]
    GQ --> CLEAN["gq clean [OPTIONS] JOB..."]
    GQ --> LIST["gq list [OPTIONS]"]
    GQ --> TOPO["gq topo [OPTIONS]"]
```

## Global options

| Option          | Default | Meaning                                                                                                 |
| --------------- | ------- | ------------------------------------------------------------------------------------------------------- |
| `-v, --verbose` | Warn    | Increase log verbosity. `-v` is Info, `-vv` is Debug, and `-vvv` is Trace (further repeats stay Trace). |
| `-q, --quiet`   | off     | Disable all logging. Conflicts with `--verbose`. Data still prints.                                     |
| `-h, --help`    |         | Print help.                                                                                             |
| `-V, --version` |         | Print the version.                                                                                      |

`--verbose` and `--quiet` are global and may appear before or after the
subcommand. `RUST_LOG` is honored unless `--quiet` is set.

## gq run

```text
gq run [OPTIONS] [COMMAND]...
```

| Option                         | Default           | Meaning                                                                                                                                 |
| ------------------------------ | ----------------- | --------------------------------------------------------------------------------------------------------------------------------------- |
| `-i, --include <A,B-C,...>`    | all cards         | Keep only card indices in the listed inclusive ranges. Conflicts with `--exclude`.                                                      |
| `-x, --exclude <A,B-C,...>`    | none              | Drop card indices in the listed inclusive ranges. Conflicts with `--include`.                                                           |
| `--max-vram <SIZE_OR_PERCENT>` | 100 MiB used      | Require used VRAM to be at most the threshold. Conflicts with `--min-vram`.                                                             |
| `--min-vram <SIZE_OR_PERCENT>` | unset             | Require free VRAM to be at least the threshold. Conflicts with `--max-vram`.                                                            |
| `--max-utilization <PERCENT>`  | unset             | Require utilization to be at most the threshold. Alias: `--max-util`.                                                                   |
| `--max-foreign-apps <COUNT>`   | 0                 | Require at most this many apps owned by other users. Apps with unreadable owners count as foreign.                                      |
| `--max-any-apps <COUNT>`       | unset             | Require at most this many apps in total, regardless of owner.                                                                           |
| `--probe-count <COUNT>`        | 1                 | How many probes in a row a card has to pass. Alias: `--probe-cnt`. See [how to choose the timing](workflow.md#choose-the-timing).       |
| `--probe-interval <SECONDS>`   | 1                 | Time between two of these probes, and the time that a program gets to load after it has [appeared](run.md#changes-on-a-card) on a card. |
| `-k, --count <COUNT>`          | 1                 | Number of cards to select.                                                                                                              |
| `--strategy <STRATEGY>`        | `first`           | Card ordering: `first`, `min-used`, or `topology-aware`.                                                                                |
| `--share <SIZE_OR_PERCENT>`    | whole cards       | Reserve only this much VRAM on each card, so that other jobs with `--share` can [use the rest](run.md#sharing-a-card).                  |
| `--poll <SECONDS>`             | 10                | Longest pause between two looks at cards that are in use.                                                                               |
| `--timeout <SECONDS>`          | 0                 | Exit 75 after this many seconds of waiting. Zero waits forever.                                                                         |
| `--after <JOB,...>`            | none              | Start only once these jobs have succeeded. Takes ids and inclusive ranges, such as `3,5-7`.                                             |
| `--priority <NUMBER>`          | 0                 | Start ahead of all waiting jobs with a lower priority. May be negative.                                                                 |
| `--no-wait`                    | off               | Do not wait for cards that are in use. Conflicts with explicit `--poll` or `--timeout`, and with `--after`. Alias: `--no-waiting`.      |
| `--dir <DIRECTORY>`            | current directory | Change directory before running the command. Aliases: `--change-directory`, `--cd`.                                                     |
| `-e, --env <KEY=VALUE>`        | none              | Set an environment variable for the child. Repeatable.                                                                                  |
| `--dry-run`                    | off               | Probe and select once, print the decision, and do not run a command. Conflicts with `--after`.                                          |
| `COMMAND...`                   |                   | Program and arguments. Optional only with `--dry-run`.                                                                                  |

The command is executed directly, without a shell.
Use `sh -c '...'` when shell syntax is needed.
`CUDA_VISIBLE_DEVICES`, `GQ_CARDS`, and `GQ_JOB_ID` are reserved and are set by `gq` on the child.
`gq` also sets `CUDA_DEVICE_ORDER=PCI_BUS_ID`, and rejects any other value in `--env`.

Filter semantics are described in [filters.md](filters.md).
Wait and execution semantics are described in [run.md](run.md).

## gq add

```text
gq add [OPTIONS] COMMAND...
```

`gq add` queues a command to run in the background and prints the id of its job.
It accepts the options of `gq run`, except `--no-wait` and `--dry-run`.
It exits 0 once the job is queued, 64 for a request that cannot be satisfied, and 126 or 127 if the command cannot be run.
[jobs.md](jobs.md) describes what happens next.

## gq status

```text
gq status [OPTIONS] [JOB]...
```

`gq status` lists the jobs and says why the waiting ones wait.
It shows all running jobs, the next 10 that wait, and the last 10 that have ended, and counts the rest.
`JOB` is an id or an inclusive range, such as `3` or `5-7`; given any, `gq` prints everything it knows about these jobs instead.

| Option                  | Default  | Meaning                                                                           |
| ----------------------- | -------- | --------------------------------------------------------------------------------- |
| `-a, --all`             | off      | Show every job.                                                                   |
| `-f, --format <FORMAT>` | `pretty` | Output format: `pretty`, `json`, or `csv`. The last two always contain every job. |

| State       | Meaning                                                                                                                                              |
| ----------- | ---------------------------------------------------------------------------------------------------------------------------------------------------- |
| `waiting`   | The job waits for cards, or for other jobs. The reason is computed from the queue and one probe.                                                     |
| `running`   | Its command runs.                                                                                                                                    |
| `done`      | Its command exited with 0.                                                                                                                           |
| `failed`    | Its command exited with another code, was killed by a signal, or never started, as after a timeout or when a job given to `--after` did not succeed. |
| `cancelled` | The user ended it with `gq cancel`.                                                                                                                  |
| `lost`      | It was killed together with its `gq` process, or the host went down. The exit code is unknown.                                                       |

## gq log

```text
gq log [OPTIONS] [JOB]
```

`gq log` prints the output of a background job, or of the newest one if no job is given.
`gq logs` does the same.

| Option                | Default   | Meaning                                                        |
| --------------------- | --------- | -------------------------------------------------------------- |
| `-f, --follow`        | off       | Print new output as it arrives, until the job ends.            |
| `-n, --lines <COUNT>` | all lines | Start with the last lines instead of the beginning of the log. |

## gq cancel

```text
gq cancel [OPTIONS] JOB...
```

`gq cancel` takes waiting jobs out of the queue and stops running ones, in the background or in another terminal.
`JOB` is an id or an inclusive range, such as `3` or `5-7`.
`gq kill` does the same.

A running command gets SIGTERM, then has 30 seconds to end by itself.
What is left of the job after that is killed, including processes that the command started in sessions of their own.
`gq cancel` returns when the jobs are gone.
It exits 0, also if a job had ended already, and 1 if a job does not exist or cannot be stopped.

| Option        | Default | Meaning                                                       |
| ------------- | ------- | ------------------------------------------------------------- |
| `-a, --all`   | off     | Cancel every job of yours. Conflicts with `JOB`.              |
| `-f, --force` | off     | Kill running commands at once instead of asking them to stop. |

## gq wait

```text
gq wait [JOB]...
```

`gq wait` returns when the jobs have ended, and tells how each of them did.
Without `JOB`, it waits for all jobs of yours that wait or run at that moment.
It exits with the code of the first job that failed, or 0 if none did.
If nobody knows the code of a job, because it was killed with its `gq` process or gave up in the queue as a `gq run`, that code is 1.

## gq retry

```text
gq retry [OPTIONS] JOB...
```

`gq retry` queues jobs again that have failed, were cancelled, or got lost, and prints the ids of the new jobs.
`JOB` is an id or an inclusive range, such as `3` or `5-7`.
Each new job runs in the background, also if the old one was a `gq run`, with the same options, command, and directory.
It gets the environment of the shell that runs `gq retry`.

Jobs that still wait or run are skipped, and so are those that have succeeded unless `--force` is given.
Of jobs that depend on each other through `--after`, the new ones depend on each other in the same way.
If one of the jobs cannot be repeated, for example because its directory is gone, none is.
The exit code is that of `gq add`, and 1 if there was nothing to retry.

| Option        | Default | Meaning                               |
| ------------- | ------- | ------------------------------------- |
| `-f, --force` | off     | Also repeat jobs that have succeeded. |

## gq clean

```text
gq clean [OPTIONS] JOB...
```

`gq clean` removes jobs that have ended from the list, and deletes their log files.
`JOB` is an id or an inclusive range, such as `3` or `5-7`.
Jobs that wait or run are skipped, and so is a job that another one still [starts after](jobs.md#chain-jobs).

| Option      | Default | Meaning                                                |
| ----------- | ------- | ------------------------------------------------------ |
| `-a, --all` | off     | Remove every job that has ended. Conflicts with `JOB`. |

## gq list

```text
gq list [OPTIONS]
```

`gq list` probes the cards and prints their current status.
It accepts the same filter options as `gq run` (`--include`, `--exclude`, `--max-vram`, `--min-vram`, `--max-utilization`, `--max-foreign-apps`, `--max-any-apps`, `--probe-count`, and `--probe-interval`).
A card that belongs to a running job is marked with it, as in `Job 12`.
A card that several jobs share is marked with all of them, as in `Jobs 12,13`.
A free card that a waiting job is about to get, or keeps until it has enough of them, is marked as in `For job 13`.
Of the others, a card that passes the idle predicate is marked `Available`, and the rest are marked `In use`.
With `--probe-count` above 1, a card on which a program has [started or ended](run.md#changes-on-a-card) in the meantime is marked `Settling`.

| Option                  | Default  | Meaning                                    |
| ----------------------- | -------- | ------------------------------------------ |
| `-f, --format <FORMAT>` | `pretty` | Output format: `pretty`, `json`, or `csv`. |

## gq topo

```text
gq topo [OPTIONS]
```

`gq topo` queries `nvidia-smi topo -m` and prints the link matrix.
With one GPU it warns that the topology cannot be determined and exits 0.

| Option                  | Default  | Meaning                                    |
| ----------------------- | -------- | ------------------------------------------ |
| `-f, --format <FORMAT>` | `pretty` | Output format: `pretty`, `json`, or `csv`. |

## Output formats

`gq list` output has the columns or fields `index`, `memory_total_mib`, `memory_used_mib`, `memory_free_mib`, `utilization_percent`, `status`, and `jobs`.
`status` is `Reserved`, `Kept`, `Available`, `Settling`, or `In use`.
`jobs` lists the ids of the jobs that a card is reserved or kept for: an array in JSON, separated by spaces in CSV.

- `pretty` prints a table.
- `json` prints a compact JSON array of objects.
- `csv` prints a header row followed by one row per card.

`gq status` output has the columns or fields `id`, `state`, `priority`, `inside`, `gpus`, `exit_code`, `note`, `submitted`, `started`, `ended`, `options`, `command`, `directory`, and `log`.
`inside` is the job whose cards a [run inside a job](run.md#runs-inside-a-job) uses.
`note` is the reason why a job waits, or what went wrong.
Times are in seconds since the epoch.
`options` is what the job asks for, as in `-k 2`.
`gpus`, `options`, and `command` are arrays in JSON; in CSV, cards are separated by spaces and the other two are quoted for a shell.

`gq topo` describes pairwise links.
The pretty matrix and JSON include both directions for each pair; CSV lists each unordered pair once.

- `pretty` prints a matrix with `H`, `M`, and `L` quality letters.
  On a terminal it uses color unless `NO_COLOR` is set.
- `json` prints a nested object keyed by card, with `link` and `quality` fields for every other card.
  The diagonal is omitted.
- `csv` prints the columns `card a`, `card b`, `link`, and `quality`.

`gq run` has no format option.
Logs go to stderr.
A dry-run decision goes to stdout.
stdout keeps the single result line; selection details go to the stderr log, visible with `-v` (idle rule) and `-vv` (per-card reasons).
A running child inherits gq's standard input, output, and error.

## Exit codes

| Code  | Meaning                                                                                                                                                                                                                                        |
| ----- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| 0     | Success, including help and version output.                                                                                                                                                                                                    |
| 1     | Internal or configuration error; probe error in `gq list`, `gq topo`, or `--dry-run`; no cards reported; topology matrix disagrees with the usage probe; working directory disappeared before spawn; a job given to `--after` did not succeed. |
| 64    | Usage error, such as an unknown flag, invalid value, impossible filter, or missing command without `--dry-run`.                                                                                                                                |
| 75    | Transient failure: no matching idle GPUs under `--no-wait` or `--dry-run`, timeout expired, or probe failure under `--no-wait`. Retry later.                                                                                                   |
| 126   | Permission denied for the command or working directory, or the file is not a valid executable format.                                                                                                                                          |
| 127   | Command or its `#!` interpreter was not found.                                                                                                                                                                                                 |
| 128+n | Terminated by signal `n` (for example 143 is SIGTERM). `gq` also returns this when it forwarded the signal to the child. A run that was cancelled with `gq cancel` returns 143.                                                                |
| other | A child exit code not covered above, 0 through 255.                                                                                                                                                                                            |

## Environment variables

| Variable         | Default              | Meaning                                                                                                    |
| ---------------- | -------------------- | ---------------------------------------------------------------------------------------------------------- |
| `GQ_STATE_DIR`   | `$XDG_STATE_HOME/gq` | Where `gq` keeps its jobs, in one directory per host. `XDG_STATE_HOME` defaults to `~/.local/state`.       |
| `GQ_RUNTIME_DIR` | `/tmp`               | Where `gq` keeps its lock files, in `gq-<uid>`. It must be on a local disk and the same for all processes. |
| `GQ_NVIDIA_SMI`  | `nvidia-smi`         | The probe program.                                                                                         |
| `RUST_LOG`       | unset                | Overrides the log level unless `--quiet` is set.                                                           |
| `NO_COLOR`       | unset                | Disables color.                                                                                            |

`GQ_STATE_DIR` and `GQ_RUNTIME_DIR` must be absolute paths.

## Logging

Logs are written to stderr with timestamps and levels.
Data and decisions are written to stdout.

- Default level is Warn: warnings and errors only, such as degraded or contradictory requests, probe failures, and candidate shortfalls.
- `-v` enables Info: idle thresholds, changed wait reasons, starting cards, and the effective candidate scope when `--include` or `--exclude` is set.
- `-vv` enables Debug: excluded indices, the unfiltered `N/N` candidate count, per-GPU idle decisions with the computed threshold and app counts, changes of the programs on a GPU, selection ranking and topology target tuples, and the next probe delay with the remaining timeout.
- `-vvv` enables Trace, including full `nvidia-smi` output.
  Further repeats stay at Trace.
- `-q` disables logging entirely.
- `RUST_LOG` can override the level unless `-q` is used.
- Color is used only when stderr is a terminal and `NO_COLOR` is unset.

A run that has to wait prints one `gq: ...` line when it is queued and one when it starts; `-q` hides them.
The same reason to wait again is logged at Debug; Info is reserved for changes in the reason.
Probes that take longer than `--timeout` warn once, naming `--timeout`, `--probe-count`, and `--probe-interval` as the fix.
Unhandled errors print `Error: ...` to stderr unless `--quiet` is set.

## Completion and man page

Run `gq --help` for commands and `gq run --help` for every flag.
Shell completion is generated at build time or at runtime; the man page is generated at build time.

### Which file to use

| Shell      | Generated file | Install path                                                                 |
| ---------- | -------------- | ---------------------------------------------------------------------------- |
| Bash       | `gq.bash`      | `~/.local/share/bash-completion/completions/gq`                              |
| Zsh        | `_gq`          | a directory on `$fpath`, for example `~/.local/share/zsh/site-functions/_gq` |
| Fish       | `gq.fish`      | `~/.config/fish/completions/gq.fish`                                         |
| Elvish     | `gq.elv`       | `~/.config/elvish/lib/gq.elv`, then `use gq`                                 |
| PowerShell | `_gq.ps1`      | dot-source it from `$PROFILE`                                                |

The files are produced under `target/<profile>/completions` by a local build, with `debug` or `release` as the profile.
To install the Bash, Zsh, and Fish files from a release build:

```sh
install -Dm644 target/release/completions/gq.bash ~/.local/share/bash-completion/completions/gq
install -Dm644 target/release/completions/_gq ~/.local/share/zsh/site-functions/_gq
install -Dm644 target/release/completions/gq.fish ~/.config/fish/completions/gq.fish
```

For Elvish, copy `gq.elv` to `~/.config/elvish/lib/gq.elv` and add `use gq` to `rc.elv`.
For PowerShell, copy `_gq.ps1` anywhere and add `. path\to\_gq.ps1` to `$PROFILE`.

Homebrew, the AUR package, and the `.deb` and `.rpm` packages install the completions and the man page automatically.
Release archives contain `completions/` and `man/gq.1`, and the loose release assets include `gq.bash`, `_gq`, `gq.fish`, `gq.elv`, `_gq.ps1`, and `gq.1`.
The install script, `cargo binstall`, and `cargo install` install only the binary, so either use dynamic completion or fetch the generated files from a release.

### Static versus dynamic completion

Static scripts are a build-time snapshot of the CLI.
They are self-contained and add little to shell startup, but they must be reinstalled after every upgrade.
Dynamic completion needs no generated files and always matches the installed binary, at the cost of one `gq` invocation per completion.
Add one of these lines to the shell startup file:

```sh
# bash
source <(GQ_COMPLETE=bash gq)

# zsh
source <(GQ_COMPLETE=zsh gq)

# fish
GQ_COMPLETE=fish gq | source
```

### Man page

Install the man page and read it:

```sh
install -Dm644 target/release/man/gq.1 ~/.local/share/man/man1/gq.1
mandb
man gq
```

`mandb` is only needed when new man pages are not found automatically.
Without installing, `man ./gq.1` reads the generated page in place.
