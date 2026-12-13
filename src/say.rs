//! Everything this program tells the runner. The runner obeys commands in a job's output, and an archive's names,
//! GitHub's answers and the repository's files can hold one.

/// Keeps text on one line and breaks its commands: `::name::` counts at the start of a line, `##[name]` anywhere.
fn plain(text: &str) -> String {
    text.replace(char::is_control, " ").replace("##[", "## [")
}

#[expect(clippy::print_stderr, reason = "the one place that logs")]
pub(crate) fn log(text: &str) {
    eprintln!("ci-setup: {}", plain(text));
}

/// Shows a warning on the run's page, where a green job's log would not be read.
#[expect(clippy::print_stdout, reason = "the one place that warns")]
pub(crate) fn warn(text: &str) {
    println!("::warning title=ci-setup::{}", plain(text).replace('%', "%25"));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn breaks_every_command() {
        for (text, safe) in [
            ("a\n::stop-commands::x", "a ::stop-commands::x"),
            ("a\r::error::x", "a ::error::x"),
            ("../##[stop-commands]x", "../## [stop-commands]x"),
            ("###[##[error]x", "### [## [error]x"),
            ("#\n#[error]x", "# #[error]x"),
            ("target/a#b [c]", "target/a#b [c]"),
        ] {
            assert_eq!(plain(text), safe);
        }
    }
}
