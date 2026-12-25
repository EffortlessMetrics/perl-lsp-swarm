//! Telling the user that a debugged program has no input (#19931).
//!
//! The launch prelude gives the program an empty STDIN, because the real one
//! carries the debugger's commands. A program that asks for input then sees end
//! of file, which is puzzling unless the console says why.

pub(super) const NO_INPUT_NOTICE: &str = "This program uses standard input. While debugging there \
     is nothing to read there, so it gets end of file.\n";

/// Whether the program's own text reads STDIN: by name, or through `<>` when it
/// has no arguments to open instead.
///
/// This only decides whether to show [`NO_INPUT_NOTICE`], so a look at the text
/// is enough. Asking whether STDIN is a terminal is not a read.
pub(super) fn uses_standard_input(source: &[u8], has_arguments: bool) -> bool {
    let source = String::from_utf8_lossy(source);
    let mut in_pod = false;
    for line in source.lines() {
        if line.starts_with("=cut") {
            in_pod = false;
            continue;
        }
        in_pod |= line.strip_prefix('=').is_some_and(|rest| rest.starts_with(char::is_alphabetic));
        if in_pod || line.trim_start().starts_with('#') {
            continue;
        }
        if matches!(line.trim_end(), "__END__" | "__DATA__") {
            break;
        }
        if names_stdin(line) || (!has_arguments && (line.contains("<>") || line.contains("<<>>"))) {
            return true;
        }
    }
    false
}

fn names_stdin(line: &str) -> bool {
    line.match_indices("STDIN").any(|(start, name)| {
        let (before, after) = (&line[..start], &line[start + name.len()..]);
        let is_word = |c: char| c.is_alphanumeric() || c == '_';
        let test = before.trim_end_matches(['*', '\\', '(', ' ', '{']);
        !before.ends_with(is_word) && !after.starts_with(is_word) && !test.ends_with("-t")
    })
}

#[cfg(test)]
mod tests {
    use super::uses_standard_input;

    #[test]
    fn a_read_of_standard_input_is_noticed() {
        for source in [
            "my $l = <STDIN>;",
            "while (<>) { print }",
            "while (<<>>) { print }",
            "read(STDIN, my $b, 1);",
            "my $in = \\*STDIN;",
            "print 'x' if -t STDIN; my $l = <STDIN>;",
            "=pod\n\ntext\n\n=cut\n<STDIN>;",
        ] {
            assert!(uses_standard_input(source.as_bytes(), false), "{source}");
        }
    }

    #[test]
    fn other_programs_get_no_notice() {
        for source in [
            "print 1;",
            "# <STDIN>\nprint 1;",
            "print 'terminal' if -t STDIN;",
            "print 1 if -t *STDIN && -t STDOUT;",
            "print $MY_STDIN, $STDIN2;",
            "=pod\n\n<STDIN>\n\n=cut\nprint 1;",
            "print 1;\n__END__\n<STDIN>",
        ] {
            assert!(!uses_standard_input(source.as_bytes(), false), "{source}");
        }
    }

    #[test]
    fn the_diamond_reads_the_arguments_first() {
        assert!(!uses_standard_input(b"while (<>) { print }", true));
        assert!(uses_standard_input(b"print <STDIN>;", true));
    }
}
