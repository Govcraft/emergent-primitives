//! Independent prohibition assessment for Emergent.
use assessment_common::{Modality, run_norm};

fn main() -> std::process::ExitCode {
    run_norm(Modality::Prohibition)
}
