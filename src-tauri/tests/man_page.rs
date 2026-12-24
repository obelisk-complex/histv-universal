//! Every long option of `histv-cli` appears in `man/histv-cli.1`.
#![cfg(feature = "cli")]

use clap::CommandFactory;

// `cli` belongs to the binary, so it is compiled in by path.
#[path = "../src/cli.rs"]
#[allow(dead_code)]
mod cli;

#[test]
fn man_page_documents_every_long_option() {
    let page = include_str!("../../man/histv-cli.1").replace("\\-", "-");
    let is_name = |c: char| c.is_ascii_alphanumeric() || c == '-';
    let mut command = cli::CliArgs::command();
    command.build(); // adds --help and --version

    let missing: Vec<String> = command
        .get_arguments()
        .filter_map(|arg| arg.get_long())
        .map(|long| format!("--{long}"))
        .filter(|flag| {
            !page
                .match_indices(flag.as_str())
                .any(|(i, _)| !page[i + flag.len()..].starts_with(is_name))
        })
        .collect();

    assert!(missing.is_empty(), "man/histv-cli.1 lacks {missing:?}");
}
