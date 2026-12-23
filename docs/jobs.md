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
- The files as they are when the job starts, not when it was added.
- `GQ_JOB_ID`, along with the variables that every [run](run.md#execution) gets.
- An empty standard input.
- A log file as standard output and standard error: `~/.local/state/gq/<hostname>/logs/<id>.log`.

Python holds back output that goes to a file, so `gq` sets `PYTHONUNBUFFERED=1` unless you have set it to something else.
`-e PYTHONUNBUFFERED=` restores the usual behavior.

## What keeps a job going

There is no daemon.
Each background job has a small `gq` process of its own, which waits for cards, runs the command, and records how it ended.
It has left your session, so the job goes on after you close the terminal or lose the connection.

- A few hosts stop all processes of users who log out: those with `KillUserProcesses=yes` in `logind.conf`.
  There, run `loginctl enable-linger` once and start jobs with `systemd-run --user --scope gq add ...`.
- A reboot ends all jobs, and they do not start again by themselves.
