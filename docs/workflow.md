# Typical workflow

`gq` looks after the GPUs of one host.
It decides which cards a command gets, and when, and keeps them for the command until it ends.

## Inspect the host

Start with the cards and your jobs:

```sh
gq
```

It prints the tables of `gq list` and [`gq status`](jobs.md#look-after-the-jobs).
`gq list` has one row per card with total, used, and free memory, plus utilization and a status.
A card that is reserved or kept for a `gq` job shows that job, a card that passes the idle predicate is marked `Available`, and the rest are marked `In use`.
The predicate is the same one `gq run` uses, so the listing previews what a default run would accept.

On a host with several cards, look at the links between them as well:

```sh
gq topo
```

`gq topo` prints the pairwise link matrix from `nvidia-smi topo -m`, with `H`, `M`, and `L` quality letters.
Use it to decide which cards belong in the same `-k` group.

All of these commands accept `-f json` and `-f csv` for scripts:

```sh
gq status -f json
gq list -f json
gq topo -f csv
```

For one multi-card job, use the matrix through topology-aware selection:

```sh
gq run -k 2 --strategy topology-aware -- torchrun --nproc_per_node=2 train.py
```

Topology-aware selection scores whole `-k` groups and waits for the best-connected idle group instead of falling back to a weaker one.
[Topology-aware selection](topology.md) describes the scoring.

## Run one task

For a single task, run it directly.

```sh
gq run -- python train.py
```

`gq` selects one idle card, reserves it, sets `CUDA_VISIBLE_DEVICES` and `GQ_CARDS`, and runs the command without a shell.
It exits with the child status.

When no card is free, it waits for one.
Options say what to wait for, and how long:

```sh
gq run -k 2 --min-vram 8G --max-util 5 --poll 30 --timeout 3600 -- python train.py
```

- `--min-vram 8G` requires at least 8 GiB free on each selected card. It replaces the default used-memory test of 100 MiB.
- `--max-util 5` requires utilization at or below 5 percent. The long form is `--max-utilization`.
- `--poll 30` probes at least every 30 seconds. The default is 10.
- `--timeout 3600` exits 75 after an hour of waiting. The default is 0, which waits forever.

The timeout bounds the wait, not the command.
Once the child starts, `gq` stays until it exits.

Preview the decision before committing:

```sh
gq run -i 2-5 -k 2 --dry-run
```

`--dry-run` makes one selection attempt.
It prints `would run on GPUs <indices>` and exits 0 on success, or prints `no GPUs match the current constraints` and exits 75.
stdout keeps the single result line; selection details go to the stderr log, visible with `-v` (idle rule) and `-vv` (per-card reasons).
It ignores `--poll` and does not wait.
`<indices>` is the comma-separated list that the probe selects, so the example above prints `would run on GPUs 2,3` only when cards 2 and 3 are the ones chosen.

## Run many tasks

Add as many jobs as you like.
Each one waits in the background until enough cards are idle and not reserved by another job, so they never overlap:

```sh
for config in a.toml b.toml c.toml; do
    gq add -- python train.py --config "$config"
done
```

They start first come, first served, together with any `gq run` that waits; [Order](run.md#order) has the details.
You can log out in the meantime.
[Background jobs](jobs.md) describes where their output goes, and how to stop, repeat, and chain them.

If one card has room for several of these jobs, let them [share](run.md#sharing-a-card) it with `--share`.

A script that has more to do afterwards can wait for all of them:

```sh
gq wait && python summarize.py
```

Do not treat `--min-vram` or `--max-util` as a lock.
They observe the cards at probe time and reserve nothing; the [reservation](run.md#reservation) does.

## Choose the timing

By default, a job starts as soon as `gq` sees a free card.
That is right if all programs on the host are yours and run through `gq`.
Among other programs, a free card can be deceptive: if someone runs one program after another, the card only looks free in between.
So let `gq` watch a card for a while before a job starts on it:

```sh
gq run --probe-count 4 --probe-interval 5 -- python train.py
```

The card has to pass four probes, five seconds apart, so it has to stay free for 15 seconds.
`gq` counts [from the last change](run.md#changes-on-a-card): when a program starts or ends on the card, all probes before that are forgotten.
How long to watch is up to you, because only you know the programs on your host:

- **Long enough** to see the next program coming.
  Compare the 15 seconds with the time that others need between two programs, and with the time that a program takes to load before it fills the memory.
- **Short enough** not to be in the way.
  A job waits for so long even if the card has been free all night, because `gq` only watches while a job needs it to.
  Jobs with the same filters do so together, so ten of them for ten free cards take as long as one.
  After a program outside `gq` has ended, it can take another `--poll` seconds until `gq` notices.

| Programs outside `gq`                 | Options                               | A card has to stay free for |
| ------------------------------------- | ------------------------------------- | --------------------------- |
| none                                  | none                                  | no time at all              |
| started by hand now and then          | `--probe-count 3 --probe-interval 5`  | 10 seconds                  |
| started by scripts, one after another | `--probe-count 7 --probe-interval 10` | 1 minute                    |

To watch for a longer time, raise the interval first, because every probe runs `nvidia-smi` twice.
But keep it shorter than the programs that `gq` should notice: one that starts and ends between two probes leaves no trace.
On a card that many jobs [share](run.md#sharing-a-card), programs start and end all the time, so do not wait for a long quiet period there.

`gq run --dry-run` and `gq list` take the same options, which is a good way to try them.
An alias saves the typing: `alias gqa='gq add --probe-count 4 --probe-interval 5'`.

## Role boundary

```mermaid
flowchart LR
    A["Shell, script, or Makefile"] --> B["gq run or gq add"]
    B --> C["Wait for the turn and for cards"]
    C --> D["Reserve the cards"]
    D --> E["Command"]
```

`gq` manages the jobs of one user on one host.
That takes no daemon, no root, and no administrator: each job has a `gq` process of its own, and the queue is a directory in your home.
Some things are left to others on purpose:

- **Sharing the host with other users.** `gq` only knows your jobs.
  It sees the programs of others on the cards, but nothing decides between users.
- **Limits.** `gq` does not enforce how much memory or time a command uses. `gq add -- timeout 8h python train.py` ends it after eight hours.
- **The command itself.** `gq` does not interpret it or change its arguments, and it repeats it only when you ask for that with `gq retry`.
- **Several hosts.** Each host has a queue of its own, even if they share the home directory.

A cluster scheduler that already allocates GPUs, such as Slurm or Kubernetes, replaces `gq`.
Run the job directly with the devices that the scheduler has assigned.

### Card numbers

`gq` starts the command with `CUDA_VISIBLE_DEVICES` and `GQ_CARDS` set to the selected indices in ascending order.
For `gq run`, standard input, output, error, and the exit status pass through.

Because `gq` sets `CUDA_VISIBLE_DEVICES`, the child sees only the selected cards.
CUDA renumbers the visible cards from 0 in enumeration order, and PyTorch follows the same view: with `k` selected cards, `torch.cuda.device_count()` returns `k` and the program uses logical indices 0 through `k - 1`.
Write the program against logical indices starting at 0 and let `gq` map them to physical cards.
`GQ_CARDS` holds the physical indices for logs and records.

## Exit status for wrappers

Two codes matter to a wrapper:

- 64 is a bad or impossible request: an unknown flag, invalid value, impossible filter, or a missing command without `--dry-run`. Do not retry it.
- 75 is transient: no idle match under `--no-wait` or `--dry-run`, an expired timeout, or a probe failure under `--no-wait`. Retry later.

The full table is in the [CLI reference](cli.md#exit-codes), including child statuses and signal exits.

`--no-wait` is for callers that have something better to do than wait.
It exits 75 if no card is free.
It conflicts with explicit `--poll` or `--timeout`.

```sh
gq run --no-wait -- python eval.py --device cuda
if [ "$?" -eq 75 ]; then
    python eval.py --device cpu
fi
```

There is no need for a loop around it: without `--no-wait`, `gq run` waits by itself and keeps its place in the queue.

A child can also exit 64 or 75 on its own, and `gq` passes that status through.
A wrapper cannot tell those apart from a selection failure.
