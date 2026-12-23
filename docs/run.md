# Run lifecycle

`gq run` validates the request, probes the cards, selects and reserves a group, and runs one command with the selected card indices in `CUDA_VISIBLE_DEVICES` and `GQ_CARDS`.

## Flow

```mermaid
flowchart TD
    A["Validate request"] --> B["Join the queue, except with dry-run"]
    B --> C{"Topology-aware with k greater than 1?"}
    C -->|yes| D["Query topology once, bounded by timeout"]
    C -->|no| E["Enter wait loop"]
    D --> D1{"Query succeeded?"}
    D1 -->|no| D2["Exit 1, or 75 if the timeout expired"]
    D1 -->|yes| E
    E --> E1["Wait until the jobs given to --after have succeeded, or exit 1"]
    E1 --> F{"Timeout expired?"}
    F -->|yes| G["Exit 75"]
    F -->|no| H["Probe all GPUs once, bounded by timeout"]
    H --> I{"Probe succeeded?"}
    I -->|no| J{"Dry-run or no-wait?"}
    J -->|dry-run| K["Exit 1 with the probe error"]
    J -->|no-wait| L["Warn and exit 75"]
    J -->|neither| M["Warn, sleep until the queue changes or the poll interval ends, retry"]
    M --> E1
    I -->|yes| N["Drop cards that can never satisfy the request"]
    N --> O{"Enough candidates?"}
    O -->|no, first probe| P["Exit 64"]
    O -->|no, later probe| Q["Warn"]
    Q --> M
    O -->|yes| R["Apply idle memory, utilization, and app predicate"]
    R --> R1["Drop cards that are reserved, unless all share them, or usable by a job ahead"]
    R1 --> S["Select cards with the configured strategy"]
    S --> T{"Selection found?"}
    T -->|no| U{"Dry-run or no-wait?"}
    U -->|dry-run| V["Print no match and exit 75"]
    U -->|no-wait| V2["Warn and exit 75"]
    U -->|neither| Q
    T -->|yes| T1{"Probed often enough?"}
    T1 -->|no| T2["Sleep until it is time for the next probe"]
    T2 --> E1
    T1 -->|yes| W{"Dry-run?"}
    W -->|yes| X["Print the decision and exit 0"]
    W -->|no| Y0["Reserve the cards"]
    Y0 --> Y["Spawn the command with CUDA_VISIBLE_DEVICES and GQ_CARDS"]
    Y --> Z["Wait for the child and forward SIGHUP, SIGINT, and SIGTERM"]
    Z --> AA["Exit with the child status or 128+n"]
```

## Validation

The request is checked before the first probe:

- Without `--dry-run`, a command is required.
- The command's program name must not be empty.
- `--dir` must name an existing directory.
- `--env` must not set `CUDA_VISIBLE_DEVICES`, `GQ_CARDS`, or `GQ_JOB_ID`, which `gq` sets for the child, or a `CUDA_DEVICE_ORDER` other than `PCI_BUS_ID`.
- The probes should fit in a non-zero `--timeout`; a `--probe-count` and `--probe-interval` that take too long log a warning before probing.

A validation failure is a usage error and exits 64.
The directory is checked again by the operating system at spawn time, so a directory that disappears after validation produces exit 1.

## Topology query

With `--strategy topology-aware` and `-k` greater than 1, `gq` runs `nvidia-smi topo -m` once before the wait loop.
The query shares the timeout budget and each `nvidia-smi` call is capped at 10 seconds or the remaining budget, whichever is shorter.

The topology query is not retried.
A failure exits 1, unless the timeout has already expired, in which case it exits 75.
If a candidate card index is outside the topology matrix, `gq` treats the two `nvidia-smi` outputs as inconsistent and exits 1.

With `-k 1`, topology-aware selection warns and degenerates to the first idle card, suggesting `-k 2` or more or `--strategy first`.
No topology query is made because a single card has no pairs to score.

## Probing

A run looks at all cards at once.
By default, it starts as soon as it sees enough free cards.
With `--probe-count` above 1, it watches them first: it starts once it has probed them that many times in a row, `--probe-interval` seconds apart, and all of these probes together say that they are free.
[Choose the timing](workflow.md#choose-the-timing) helps with these numbers.
The probes of a card since the last [change](#changes-on-a-card) are combined:

- Used VRAM is the maximum.
- Free VRAM is the minimum.
- Utilization is the mean.
- The compute apps are those of the last probe.

A card that was too full in one probe, or that has too many apps, is in use at once: no further probe could change that.
The mean utilization can still drop, so it only counts in the end.

Every card is watched on its own.
One that disappears, or that is replaced by another one, starts from scratch when it is back, and has no effect on the others.
While a run watches its cards, it keeps its place in the [queue](#order), so no run behind it takes them.
A signal ends the wait at once, however many probes are left.

Each probe takes two `nvidia-smi` calls: `--query-gpu` for memory and utilization, then `--query-compute-apps=gpu_uuid,pid`.
Apps are attributed to cards by the GPU UUID.
Empty app output is normal on an idle host.
A failing or malformed app query is handled like any other probe failure.

A single `nvidia-smi` call is killed after 10 seconds or when the timeout expires.
`GQ_NVIDIA_SMI` overrides the probe program, which defaults to `nvidia-smi`.

### Changes on a card

What a card looked like before a program has started or ended on it says nothing about its present state.
So with every such change, the count for this card starts over, and the probes before it are forgotten:

- If a program has ended, the probe that shows this is the first one of the new count.
  With the default of a single probe, a run that waits for the card can start right away.
- If a program has started, the first probe is the one after the next `--probe-interval`.
  The new program is most likely still loading, so for now the card looks emptier than it is.

A run also notices programs that have started since its last look at cards in use.
Only its very first look has nothing to compare with.

What counts are the process ids that `nvidia-smi` reports, whoever they belong to.
A program that is on the card already and only needs more memory than before is no change, but the maximum of its memory usage counts.

## Wait loop

The timeout is a wall-clock budget that starts before the optional topology query.
It bounds the topology query, every `nvidia-smi` call, and the sleep between probes.
While too few cards are free, the sleep starts at one second and doubles up to the poll interval, capped by the remaining budget.
It ends early on a signal, and when another `gq` job starts or ends, which also resets it to one second.
So a freed card is noticed within moments, whatever the poll interval is.
The timeout does not limit how long the selected command runs once it has started.

| Flag                | Default | Behavior                                                                                |
| ------------------- | ------- | --------------------------------------------------------------------------------------- |
| `--poll SECONDS`    | 10      | Longest pause between two looks at cards that are in use.                               |
| `--timeout SECONDS` | 0       | Exit 75 after this many seconds of waiting. Zero waits forever.                         |
| `--no-wait`         | off     | Do not wait for cards that are in use. Conflicts with explicit `--poll` or `--timeout`. |
| `--dry-run`         | off     | Make one selection attempt, print the decision, and exit without running a command.     |

`--no-wait` still reports an impossible request as 64, because candidate validation happens before idleness is considered.
It exits 75 as soon as it finds too few cards free, or when a probe fails.

A run that has to wait says so once, and again when it starts:

```text
gq: job 12 is queued: needs 2 of 4 GPUs, 1 free (2 reserved, 1 in use)
gq: job 12 starts on GPUs 0,1 after 5m 12s
```

"Reserved" cards belong to running `gq` jobs, "kept" cards to jobs ahead in the queue, and cards "in use" fail the filters.
A run that has found its cards, but still [watches](#probing) them, says `watching GPUs 0,1 for 4s first`.
`--quiet` hides these lines.
A run that starts at once prints nothing.

When the reason for waiting changes, it logs at Info; the same reason again logs at Debug, and a candidate shortfall after the first successful probe logs at Warn.
A probe failure is a separate event and warns every time, so a flaky probe stays visible.
After every probe, Debug also reports the time until the next one and the remaining timeout budget with one decimal, so a long wait is traceable without repeating the same Info line every poll.
Info requires `-v` and Debug requires `-vv`; the default Warn level only shows warnings and errors.

When `--strategy topology-aware` misses because the best-connected group is busy, the reason names the topology target mismatch and suggests `--strategy first`.
`--dry-run` keeps its stdout line `no GPUs match the current constraints` and explains the reason on stderr with `-v`.

`--dry-run` is a single-shot mode.
It probes the cards `--probe-count` times, makes one selection attempt, and ignores `--poll`.
`--timeout` still bounds the probes and can produce 75.
If they succeed, it prints either `would run on GPUs 2,3` and exits 0, or `no GPUs match the current constraints` and exits 75.
stdout keeps the single result line; selection details go to the stderr log, visible with `-v` (idle rule) and `-vv` (per-card reasons).
A probe or topology failure exits 1, and an expired timeout exits 75.

## Probe failures and candidate shrink

When waiting normally, a failed probe logs a warning and retries after the next pause.
The timeout continues to apply.
With `--no-wait`, a probe failure exits 75; with `--dry-run`, it exits 1.

Candidate validation happens on the first successful probe.
If no card matches the filter, or fewer than `-k` cards match, `gq` exits 64 as an impossible request.
A failed probe does not count as the first successful probe, so this decision can happen on a later attempt.

After the first successful probe, the same candidate shortfall is not treated as a usage error.
`gq` logs a warning and waits, because the set of present cards can change between probes.
It does not reduce `-k` automatically.
If a probe reports no cards at all, `gq` exits 1 because there is nothing to wait for.

## Order

Runs that wait form a queue, first come first served.
A run may start before others ahead of it, but only on cards that none of them can use right now:

- A run that needs four cards keeps the ones that become idle until it has four. Later small runs cannot starve it.
- A run that waits for one particular card, as with `-i 0`, keeps no other card from anyone.
- `--no-wait` and `--dry-run` respect the queue too. They do not take a card that a waiting run is about to get.

Nobody waits for a run that is suspended with Ctrl-Z or killed.

`--priority 1` puts a run ahead of all that wait with a lower priority, which is 0 by default.
`--priority -1` suits runs that should only fill the gaps.
A priority never stops a job that is already running.

A run with `--after 3,5-7` first waits until these jobs have succeeded.
It keeps no card from anyone until then, and it exits 1 when one of them ends in any other way.

Behind a waiting run with the same filters, nothing can be left for one that needs as much or more.
So such a run does not probe the cards until it is its turn: however long a queue of similar runs is, only the first one calls `nvidia-smi`.
When that one starts or is cancelled, the next one goes on from its probes.
So with a `--probe-count` above 1, ten similar runs for ten free cards watch them once, and not ten times.

## Reservation

A card belongs to one job from the moment it is selected until the command ends, unless the job [shares](#sharing-a-card) it.
Other runs of the same user skip it, whatever `nvidia-smi` shows.
That matters most for a job that is still loading: for its first seconds or minutes the card looks idle.

Selecting and reserving is one step, so runs that start at the same time get different cards.
The reservation depends on nothing but the running processes:

- It ends when the command exits, even if the command leaves background processes behind.
- It outlives a `gq` that is killed, for as long as the command runs.
- It never outlives both, so there are no stale reservations to clean up.

Reservations live in `~/.local/state/gq/<hostname>`, with lock files in `/tmp/gq-<uid>`.
[cli.md](cli.md#environment-variables) lists the variables that move them.

`gq` only knows the jobs of its own user.
Programs that were not started through it, and all those of other users, reserve nothing; `gq` only notices them through the [filters](filters.md), once they use a card.

## Sharing a card

Small jobs can use a card together if each of them says how much of its memory it needs:

```sh
for seed in 1 2 3 4 5 6; do
    gq add --share 7G -- python small.py --seed "$seed"
done
```

On a card with 24 GiB, three of these jobs run at a time.
`--share 25%` stands for a part of whatever card the job gets.

- A job joins a card if its share and those of all others fit into the memory of the card.
  What counts is what the others have reserved, even if they do not use it yet.
- A card is only shared by jobs that all have `--share`.
- Cards that are shared already are filled up before the next one is used.
  `--strategy min-used` spreads the jobs instead.
- The [filters](filters.md) apply as usual, except that memory which the others have reserved does not count as used.
  If much more than that is in use, nobody joins.
- A job that waits for more than a shared card has left keeps others from joining, so it gets the card once the present ones have ended.

`gq` cannot enforce a share.
A job that takes more than it has reserved can make the others run out of memory, so leave some headroom.
Some frameworks take most of a card by default, whatever they need; JAX has [settings](https://docs.jax.dev/en/latest/gpu_memory_allocation.html) to change that.

## Runs inside a job

A `gq run` that is started by the command of another job uses the cards of that job.
So a shell or a script can hold a few cards and share them out:

```sh
gq run -k 4 -- bash
# In this shell:
gq run -k 2 -- torchrun --nproc_per_node=2 train.py &
gq run -- python eval.py
```

These runs take turns on the cards among themselves, and the rest of the queue does not concern them.
They never use other cards, so a higher `-k` than that of the job around them is an impossible request and exits 64.
`gq add` is different: its jobs are on their own, wherever they come from.

`gq` recognizes the job by `GQ_JOB_ID`, so `env -u GQ_JOB_ID gq run ...` asks for other cards.
Beware that the job around it keeps its own in the meantime.
On a busy host, several of these can end up waiting for each other forever.

## Execution

The command is spawned directly, without a shell.
`gq` passes any `--env` assignments, changes to `--dir`, and sets `CUDA_VISIBLE_DEVICES` and `GQ_CARDS` to the selected indices in ascending order.
`GQ_JOB_ID` holds the id of the job.
It also sets `CUDA_DEVICE_ORDER=PCI_BUS_ID`.
CUDA lists the fastest card first by default, while `nvidia-smi` goes by PCI bus, so on a host with mixed cards the same index could otherwise name a different card than the one that was selected.
Standard input, output, and error are inherited by the child.

While the child runs, `gq` sleeps and forwards SIGHUP, SIGINT, and SIGTERM.
If a forwarded signal is accepted, `gq` exits 128 plus that signal number.
Otherwise it exits with the child's own status, including 128 plus the signal number when the child was killed by a signal.

A Ctrl-C typed in the terminal is not forwarded, because the terminal already sends it to the command directly.
The command sees one interrupt, and its own exit status is passed through.

Exit codes are listed in [cli.md](cli.md#exit-codes).
