//! Controls how to select cards for use/query.

use clap::{Args, ValueEnum};

use crate::units::quantity::Vram;

/// Card ordering strategy when selecting cards.
#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum Strategy {
    /// Lowest index first.
    First,
    /// Lowest memory used first, ties broken by index.
    MinUsed,
    /// Scores each `count`-card combination by the lexicographic pair (minimum
    /// pairwise link score, sum of pairwise link scores).
    ///
    /// The target is the maximum over all candidate combinations; only
    /// available combinations exactly matching the target are eligible.
    /// Selection is strict: there is no fallback.
    TopologyAware,
}

/// Controls how many cards are selected and in what order.
#[derive(Args, Debug)]
pub struct Select {
    /// Number of cards to be selected
    #[arg(
        short = 'k',
        long,
        default_value_t = 1,
        value_parser = clap::value_parser!(u32).range(1..)
    )]
    pub count: u32,
    /// Card ordering strategy
    #[arg(long, value_enum, default_value = "first")]
    pub strategy: Strategy,
    /// Reserve only this much VRAM on each card instead of the whole card.
    ///
    /// Other jobs that share can use the rest of it. Nothing stops a job from
    /// using more than it has reserved, so leave it some headroom.
    #[arg(long, value_parser = parse_share, value_name = "X M/GB/... or Y %")]
    pub share: Option<Vram>,
}

/// Parses an amount of VRAM to reserve.
fn parse_share(input: &str) -> Result<Vram, String> {
    let share = Vram::parse(input).map_err(|err| err.to_string())?;
    if share.mib(100.0) > 0.0 {
        Ok(share)
    } else {
        Err("the job needs some memory".to_owned())
    }
}
