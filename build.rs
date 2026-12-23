#![forbid(unsafe_code)]
#![allow(
    dead_code,
    reason = "the build script only needs the clap command tree"
)]

use std::{
    env, fs, io,
    path::{Path, PathBuf},
};

use clap::{CommandFactory, ValueEnum};
use clap_complete::{Shell, generate_to};
use clap_mangen::Man;

#[path = "src/options/mod.rs"]
mod options;
#[path = "src/units/mod.rs"]
mod units;

fn main() -> io::Result<()> {
    println!("cargo::rerun-if-changed=src/options");
    println!("cargo::rerun-if-changed=src/units");

    let out_dir = env::var_os("OUT_DIR")
        .map(PathBuf::from)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "OUT_DIR is not set"))?;
    // OUT_DIR is `<profile>/build/gq-<hash>/out`, or
    // `<profile>/build/gq/<hash>/out` in newer Cargo: look for `build` instead
    // of counting levels.
    let profile_dir = out_dir
        .ancestors()
        .find(|dir| dir.ends_with("build"))
        .and_then(Path::parent)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "cannot locate the profile directory",
            )
        })?;
    let completions = profile_dir.join("completions");
    let man_dir = profile_dir.join("man");
    fs::create_dir_all(&completions)?;
    fs::create_dir_all(&man_dir)?;

    let mut command = options::cli::Cli::command();
    for shell in Shell::value_variants() {
        generate_to(*shell, &mut command, "gq", &completions)?;
    }

    let mut manpage = Vec::new();
    Man::new(command).render(&mut manpage)?;
    fs::write(man_dir.join("gq.1"), manpage)?;

    Ok(())
}
