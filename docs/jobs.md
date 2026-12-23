# Background jobs

`gq add` queues a command and returns at once:

```sh
gq add -- python train.py
```

It takes the same options as `gq run`, except `--no-wait` and `--dry-run`, and both kinds of jobs wait in [one queue](run.md#order).
It prints the id of the new job.
The id stands alone unless it goes to a terminal, so `id=$(gq add -- ./train.sh)` works.

What cannot work is refused right away, not hours later when it is the job's turn.
That includes a missing program, a missing `--dir`, and a request that no set of cards on this host can satisfy.

## What the command sees

- The environment and the directory of the shell that ran `gq add`.
  `gq` never writes the environment to disk, as it often contains secrets.
  Only what you pass with `-e` is stored, together with the other options of the job.
- The files as they are when the job starts, not when it was added.
- `GQ_JOB_ID`, along with the variables that every [run](run.md#execution) gets.
- An empty standard input.
- A log file as standard output and standard error: `~/.local/state/gq/<hostname>/logs/<id>.log`.

Python holds back output that goes to a file, so `gq` sets `PYTHONUNBUFFERED=1` unless you have set it to something else.
`-e PYTHONUNBUFFERED=` restores the usual behavior.

## Look after the jobs

`gq` alone shows the cards and the jobs, and `gq status` only the jobs:

```text
┌─────┬────────────┬──────┬─────────┬──────────────────────────────────────────────────┐
│ Job │ State      │ GPUs │ Time    │ Command                                          │
├─────┼────────────┼──────┼─────────┼──────────────────────────────────────────────────┤
│ 7   │ failed (1) │ 2    │ 12s     │ python prepare.py                                │
│ 8   │ done       │ 2    │ 14m 03s │ python prepare.py --workers 4                    │
│ 9   │ running    │ 0,1  │ 2h 10m  │ torchrun --nproc_per_node=2 train.py             │
│ 10  │ waiting    │      │ 5m 12s  │ torchrun --nproc_per_node=4 train.py             │
│     │            │      │         │ needs 4 of 4 GPUs, 1 free (2 reserved, 1 in use) │
│ 11  │ waiting    │      │ 5m 10s  │ python eval.py                                   │
│     │            │      │         │ behind job 10                                    │
└─────┴────────────┴──────┴─────────┴──────────────────────────────────────────────────┘
```

A waiting job always comes with the reason.
Time is how long a job has been waiting or running, or how long it ran.
`gq status 7` prints everything about one job, and `-f json` or `-f csv` everything about all of them.

`gq log 7` prints the output of a job, and `gq log -f` follows the newest one until it ends.

A `gq run` appears in `gq status` too, once it waits or runs.
`gq` remembers the last 100 of those that ended, and every background job until you remove it.
`gq clean --all` removes all jobs that have ended, and their logs; `gq clean 7-9` only the given ones.

## Chain jobs

```sh
id=$(gq add -- python prepare.py)
gq add --after "$id" -k 2 -- torchrun --nproc_per_node=2 train.py
```

The second job starts once the first one has succeeded and it is its turn on the cards.
If the first one fails, or is cancelled, the second one fails without starting, and so does everything that comes after it.
`--after` also takes several jobs, as in `--after 3,5-7`.

## Stop a job

```sh
gq cancel 9 11-13
```

Jobs that wait leave the queue.
A running command gets SIGTERM and has 30 seconds to end, for example to save a checkpoint; `--force` does not give it that time.
Then everything the job has started is killed, so no forgotten worker stays on the GPU.

The same happens to processes that are left when a command ends by itself, as after a crash.
A background job is over when its command is, so do not use `gq add` to start a server that puts itself into the background.
Jobs that a job has added with `gq add` are not affected.

## Wait for jobs

```sh
gq wait && python summarize.py
```

`gq wait` returns once all jobs have ended, or the given ones, as in `gq wait 9 11-13`.
It fails if one of them failed.

## Try again

```sh
gq retry 7
gq retry 9-13
```

`gq retry` queues a job once more with the same options, command, and directory, but with the environment of the present shell.
Of a range, it only repeats the jobs that have failed, were cancelled, or got lost in a reboot.
Chained jobs stay a chain.

## What keeps a job going

There is no daemon.
Each background job has a small `gq` process of its own, which waits for cards, runs the command, and records how it ended.
It has left your session, so the job goes on after you close the terminal or lose the connection.

- A few hosts stop all processes of users who log out: those with `KillUserProcesses=yes` in `logind.conf`.
  There, run `loginctl enable-linger` once and start jobs with `systemd-run --user --scope gq add ...`.
- A reboot ends all jobs, and they do not start again by themselves.
  `gq status` lists them as `lost`, and `gq retry` queues them again.
