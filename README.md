# gq

`gq` is a small job queue for the GPUs of one Linux host, for places without Slurm.
Put `gq run` or `gq add` in front of a command: `gq` waits until enough cards are free, reserves them, and runs the command with `CUDA_VISIBLE_DEVICES` set.

![gq demo](https://raw.githubusercontent.com/TeddyHuang-00/gq/refs/heads/main/assets/demo.gif)

## What it does for you

- **No clashes between your jobs.** A card belongs to one job at a time, even while the job is still loading and the card looks idle.
  Start ten jobs at once, and each gets cards of its own or waits for them.
- **Fair order.** Jobs that have to wait start first come, first served, as soon as cards are free.
  Small jobs fill the gaps without starving a big one.
- **Background jobs.** `gq add` queues a command and returns.
  The job starts when it is its turn, even after you log out, and its output goes to a log.
- **No guessing.** `gq` shows every card and every job, and why a job waits.
- **Room for small jobs.** With `--share 8G`, several jobs use one card together.
- **Nothing to set up.** `gq` is one binary, without a daemon or a configuration, and it does not need root.

See [Typical workflow](docs/workflow.md) for the supported patterns.

## Install

`gq` is intended to only work on Linux with `nvidia-smi`.
So only installation methods for linux is shown.

### `cargo binstall`

The quickest path to a prebuilt binary is [cargo-binstall](https://github.com/cargo-bins/cargo-binstall):

```sh
cargo binstall gq
```

If cargo-binstall is not installed, bootstrap it with `cargo install cargo-binstall`.

### Install script

```sh
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/TeddyHuang-00/gq/releases/latest/download/gq-installer.sh | sh
```

It puts the prebuilt binary into `~/.cargo/bin`, without root.

### Arch Linux

[`gq-bin`](https://aur.archlinux.org/packages/gq-bin) is in the AUR:

```sh
paru -S gq-bin
```

### Debian, Ubuntu, Fedora, and other distributions

Every [release](https://github.com/TeddyHuang-00/gq/releases/latest) has a `.deb` and a `.rpm` package for x86_64 and aarch64.
Download the one for your machine, then install it:

```sh
sudo apt install ./gq_*.deb   # Debian, Ubuntu
sudo dnf install ./gq-*.rpm   # Fedora, RHEL
```

The packages install the binary, the man page, and the Bash, Zsh, and Fish completions.

### Linuxbrew

```sh
brew install teddyhuang-00/app/gq
```

The formula installs the binary, the man page, and all shell completions.

### Pre-built binaries

GitHub release archives are static musl binaries for x86_64 and aarch64:

```sh
curl -LO https://github.com/TeddyHuang-00/gq/releases/latest/download/gq-x86_64-unknown-linux-musl.tar.xz
tar xf gq-x86_64-unknown-linux-musl.tar.xz
install -Dm755 gq-x86_64-unknown-linux-musl/gq ~/.local/bin/gq
```

Each archive also contains `completions/` and `man/gq.1`, and each has a `.sha256` file alongside it.
See [docs/cli.md](docs/cli.md#completion-and-man-page) for where to install the completion files.

### Build from source

Building from source requires a Rust toolchain with edition 2024 support.
To install a published release:

```sh
cargo install --locked gq
```

Or clone the repository and build it:

```sh
cargo build --release
install -Dm755 target/release/gq ~/.local/bin/gq
```

A local build writes completion scripts to `target/release/completions` and the man page to `target/release/man/gq.1`.

## Quick start

Run a command on an idle card, and wait for one if necessary:

```sh
gq run -- python train.py
```

Or queue as many as you like, and log out:

```sh
for seed in 1 2 3 4 5 6; do
    gq add -- python train.py --seed "$seed"
done
```

Look after them:

```sh
gq              # cards and jobs at a glance
gq log -f 3     # follow the output of job 3
gq cancel 4     # take job 4 out of the queue, or stop it
gq retry 1-6    # queue those again that have failed
gq wait         # return once all jobs have ended
```

Say what a job needs:

```sh
# Two cards with the best link between them
gq add -k 2 --strategy topology-aware -- torchrun --nproc_per_node=2 train.py

# Only cards 2 to 5, with at least 8 GiB free and low utilization
gq add -i 2-5 --min-vram 8G --max-util 5 -- python train.py

# Only a card that stays free for 15 seconds, on a host with other users
gq add --probe-count 4 --probe-interval 5 -- python train.py

# 8 GiB on a card that other small jobs can use as well
gq add --share 8G -- python small.py

# Start once job 7 has succeeded, ahead of all others that wait
gq add --after 7 --priority 1 -- python evaluate.py

# See what would happen, without running anything
gq run -k 2 --dry-run
```

Commands run directly, without a shell.
Use `sh -c '...'` for shell syntax.
`gq run --help` lists every option.

## Completion and man page

A local build writes completion scripts to `target/release/completions` and a man page to `target/release/man/gq.1`.
[docs/cli.md](docs/cli.md#completion-and-man-page) maps each shell to its generated file and install path, and covers dynamic completion with `GQ_COMPLETE`.

## Documentation

- [Typical GPU workflow](docs/workflow.md)
- [Run lifecycle and waiting](docs/run.md)
- [Background jobs](docs/jobs.md)
- [Filters and idle detection](docs/filters.md)
- [Topology-aware selection and calibration](docs/topology.md)
- [CLI, output, exit codes, and completion](docs/cli.md)

## License

All code are licensed under [MIT](LICENSE-MIT) OR [Apache-2.0](LICENSE-APACHE).
