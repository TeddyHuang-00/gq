# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.4.0] - 2026-12-24

### Added

- set the time between two probes
- **(run)** count again when a program starts or ends on a card
- **(run)** watch the cards one probe at a time
- **(status)** show the options of a job
- **(run)** let small jobs share a card
- **(run)** use the cards of the job around it
- **(clean)** forget jobs that have ended
- **(retry)** queue failed and lost jobs again
- **(run)** let urgent jobs go first
- **(run)** start a job after others have succeeded
- **(wait)** block until jobs have ended
- **(cancel)** stop jobs with everything they have started
- **(log)** print the output of background jobs
- **(list)** tell which idle cards are kept for a waiting job
- **(status)** show the jobs, and why they wait
- **(add)** run jobs in the background
- **(list)** show which job a card is reserved for
- **(run)** start waiting jobs in order
- **(run)** reserve cards while the command runs

### Changed

- **(queue)** give records and jobs files of their own
- **(options)** split what a job asks for from gq run
- report the reason for an exit in one place
- **(run)** move signal handling out of execution

### Performance

- **(run)** hand the probes on to the next similar job
- **(run)** sleep until a signal instead of polling

### Fixed

- **(deps)** update rust crate unicode-width to 0.2.3 (#24)
- **(deps)** update rust crate rustix to 1.1.7 (#23)
- **(deps)** update rust crate serde to 1.0.230 (#22)
- **(deps)** update rust crate itertools to 0.16.0 (#20)
- **(deps)** update rust crate serde_json to 1.0.157 (#19)
- **(deps)** update rust crate anyhow to 1.0.105 (#18)
- **(deps)** update rust crate toml to 1.2.3 (#17)
- **(deps)** update rust crate clap_complete to 4.6.12 (#16)
- **(deps)** update rust crate clap to 4.6.10 (#15)
- **(add)** log why a job ended before it ends
- **(run)** only rely on a job ahead that needs no more
- **(run)** refuse to wait for more memory than any card has
- **(queue)** refuse relative directories in the environment
- **(run)** interrupt the command once on Ctrl-C
- **(run)** number cards for CUDA the way nvidia-smi does
- **(topology)** read the config from ~/.config as documented
- **(build)** find the profile directory under the new Cargo layout
- **(deps)** update rust crate toml to 1.2.1 (#13)
- **(deps)** update rust crate toml to 1.2.0 (#11)
- **(deps)** update rust crate signal-hook to 0.4.6 (#10)
- **(deps)** update rust crate log to 0.4.35 (#9)
- **(deps)** update rust crate rustix to 1.1.6 (#8)
- **(deps)** update rust crate signal-hook to 0.4.5 (#6)
- **(deps)** update rust crate serde_json to 1.0.154 (#5)
- **(deps)** update rust crate serde to 1.0.229 (#2)
- **(deps)** update rust crate rustix to 1.1.5 (#4)

### Documentation

- **(demo)** show the queue
- describe gq as a job queue

## [0.3.0] - 2026-10-19

### Added

- **(run)** hint at -v details in dry-run output
- **(filter)** limit cards by compute apps
- **(topology)** calibrate link scores from config

### Changed

- **(run)** shorten the dry-run hint to point at -v
- **(tests)** split e2e suite into themed files
- **(layout)** nest run and topology modules under mod.rs
- **(filter)** split idle predicates and share card pipelines
- **(cli)** move clap definitions into options
- **(topology)** fold link score into data::topology
- **(data)** split query into per-source modules

### Performance

- **(data)** cache pid to uid lookups per app snapshot

### Fixed

- **(demo)** record the GIF from a fresh release build

### Documentation

- add a typical GPU workflow guide

# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.2.0] - 2026-10-18

### Added

- **(logging)** default to warnings and require -v for info
- **(logging)** explain filtering, selection, and wait decisions
- **(list)** show GB, bright bars with black text, centered headers
- **(list)** render memory and utilization bars in pretty output

### Changed

- write CSV through the csv crate and drop nom from units
- **(exec)** replace direct libc use with rustix and signal-hook constants

### Documentation

- cover install paths, completions, and a VHS demo

## [0.1.0] - 2026-10-18

### Added

- add completion/manpage generation
- **(run)** warn when topology-aware is used with one card
- **(run)** implement GPU selection, waiting, and execution
- implement list and topo commands

### Changed

- **(options)** split filter and rename pick to select
