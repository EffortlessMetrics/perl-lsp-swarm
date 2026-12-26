//! Telling the program's output apart from the debugger's own text.
//!
//! perl5db talks on the same stderr pipe the program writes to, and the program's
//! stdout is a second pipe. A launch therefore loads perl5db through a short
//! prelude ([`PRELUDE`]) that wraps everything the debugger prints in a
//! label unique to the session:
//!
//! - `<label>B<n>;` … `<label>E0;` on stderr encloses debugger text. Anything
//!   outside a pair was written by the program, whatever it looks like.
//! - `<label>S<n>;` on stdout marks the point the program had reached when
//!   debugger text `n` was written. The stderr reader waits for mark `n`, so
//!   output printed before a stop or before program end is sent before it.
//!   `F` instead of `S` says that the program has ended, so an unfinished
//!   character is sent as it is.
//!
//! Output reaches the client through the bounded event queue. When the client
//! falls behind, the readers wait instead of buffering; the pipes then fill and
//! the program itself waits, as it would on a slow terminal.

use super::super::sync_utils::{EventSender, OutputDispatch};
use super::{Arc, Duration, Mutex, Read, is_strict_prompt_candidate, json, lock_or_recover};
use std::collections::VecDeque;
use std::sync::Condvar;

/// Runs instead of perl's default `BEGIN { require 'perl5db.pl' }`.
const PRELUDE: &str = r#"BEGIN {
    package DB;    # Subs in DB are never stepped into or traced.

    # This text reaches perl through PERL5DB. Hide it from the program and
    # from any perl the program starts.
    delete $ENV{PERL5DB};

    # Both sides keep this file open, so its name can go. Windows refuses, and
    # the adapter removes it at the end.
    my $filter_path = delete $ENV{PERL_DAP_EXCEPTION_FILTERS};
    my $filters;
    if (defined $filter_path) {
        open($filters, '<', $filter_path) or die "perl-dap: cannot open $filter_path: $!";
        unlink $filter_path;
    }

    # The adapter types the commands, so no interactive line editing.
    $rl = 0;

    # Private copies, so the program may redirect or close its own handles.
    open(my $control, '>&', \*main::STDERR) or die "perl-dap: cannot copy STDERR: $!";
    open(my $mark,    '>&', \*main::STDOUT) or die "perl-dap: cannot copy STDOUT: $!";
    binmode($control);
    binmode($mark);

    # Show output as it is printed, as a terminal would.
    my $selected = select($control);
    $| = 1;
    select($mark);
    $| = 1;
    select(main::STDOUT);
    $| = 1;
    select($selected);

    *TIEHANDLE = sub { bless $_[1], $_[0] };
    *PRINT     = sub {
        my $self = shift;

        # perl routes this call through DB::sub. Asked to report a return value
        # at this depth, DB::sub would print it here, and so call this again.
        $doret = -2;

        # The program's `$,` and `$\` are for its own output. Here they would
        # break up the lines that the adapter reads.
        my $text = join '', @_;
        return 1 unless length $text;
        local ($!, $,, $\);

        # What perl writes for such text, minus its "Wide character" warning.
        utf8::downgrade($text, 1) or utf8::encode($text);
        my ($control, $mark, $label, $pid) = @$self;

        # Push out what the program printed before this point.
        my $selected  = select(main::STDOUT);
        my $autoflush = $|;
        $| = 1;
        $| = $autoflush;
        select($selected);

        # Mark this point in STDOUT too, so the adapter can keep the order.
        # A forked child shares the count, so only the first process marks.
        my $count = 0;
        my $kind  = $text =~ /^@PROGRAM_END@/ ? 'F' : 'S';
        if ($$ == $pid && print $mark $label, $kind, $self->[4] + 1, ';') {
            $count = ++$self->[4];
        }
        print $control "${label}B$count;$text${label}E0;";
    };
    *PRINTF = sub {
        my ($self, $format, @values) = @_;
        local ($,, $\);
        PRINT($self, sprintf($format, @values));
    };
    *WRITE = sub {
        my ($self, $buffer, $length, $offset) = @_;
        local ($,, $\);
        $length = length $buffer unless defined $length;
        PRINT($self, substr($buffer, $offset || 0, $length));
        $length;
    };
    *OPEN = *CLOSE = *BINMODE = sub { 1 };
    *FILENO = sub { fileno $_[0][0] };

    # Tracing sub calls would trace, and so repeat, every print below.
    $ENV{PERLDB_OPTS} =~ s/\b(?:frame|f)=\S+// if defined $ENV{PERLDB_OPTS};

    my $output = [$control, $mark, "\x1e@LABEL@", $$, 0];
    tie *DB::OUT, 'DB', $output;

    # Until perl5db opens DB::OUT it complains on STDERR instead, for example
    # about having no console on Windows. Only perl5db runs in between.
    {
        local ($^W, $@) = 0;
        tie *main::STDERR, 'DB', $output;
        my $loaded = eval { require 'perl5db.pl' };
        untie *main::STDERR;
        die $@ unless $loaded;
    }

    # Whether the adapter wants a stop at a `die` (0) or a `warn` (1). Only the
    # running program stops: not a BEGIN block, and not a forked child, which
    # shares the debugger's input.
    my $process = $$;
    my $wanted  = sub {
        return if !$filters || $$ != $process || !defined $^S || (${^GLOBAL_PHASE} || 'RUN') !~ /^(?:RUN|END)$/;

        # Seeking makes this the last-read handle, which `$.` and the text of
        # the program's next warning depend on.
        local ($!, $.);
        sysseek($filters, $_[0], 0) && sysread($filters, my $flag, 1) or return;
        return $flag eq '1';
    };

    # A report is one line, whatever separators the program has set.
    my $tell = sub {
        local ($,, $\);
        print $OUT @_;
    };

    # Name the exception to the adapter, just before the stop it belongs to.
    my $report = sub {
        my ($message, $sub) = @_;    # No sub in the main program.
        local $@;
        $message = eval { substr("$message", 0, 4096) };
        $message = '' if !defined $message;
        utf8::downgrade($message, 1) or utf8::encode($message);
        $sub = '-' if !defined $sub || $sub !~ /\A\w[\w:']*\z/;
        $tell->("\x1eraised $sub ", unpack('H*', $message), "\n");
    };

    # These replace perl5db's handlers, which add a stack trace to the
    # program's text. To stop, they leave with `goto`: the statement that
    # raised the exception is then the caller of DB::DB, so the debugger shows
    # that statement, its variables and its callers.
    $SIG{__WARN__} = sub {

        # Raised while answering a query, so not the program's. Compare whole
        # paths: a program may have the same file name. In package DB only a
        # bare `caller` is safe here: with an argument it refills the @DB::args
        # that perl5db is using.
        my @from = caller;
        my $source = $from[1] =~ /\[(.+):\d+\]\z/ ? $1 : $from[1];
        return $tell->(@_) if grep { defined && $_ eq $source } @INC{'perl5db.pl', 'dumpvar.pl'};

        # Leaving with `goto` makes DB::DB the current sub, so keep the real one
        # for the adapter's Locals query.
        $dap_raised_in = $sub;

        # Turning an object into text can run the program's code, which a step
        # must not enter. Perl adds the place to an object only now, and would
        # name this line.
        my $text = do { local $single = 0; "$_[0]" };
        $text .= " at $from[1] line $from[2].\n" if ref $_[0] && $text !~ /\n\z/;
        CORE::warn($text);
        return if $level || !$wanted->(1);
        $single = 0;
        $report->($text, do { package DB::Caller; (caller 1)[3] });
        @_      = ();
        $single = 1;
        goto &DB;
    };
    my $last_death;
    $SIG{__DIE__} = sub {

        # $^S is true inside `eval`, which catches the exception. Perl runs an
        # END block like that too, and raises its failure again at line 0.
        return if $^S || !(caller)[2] || !$wanted->(0);

        # `require` raises the exception of a failed file again, with more text.
        return if defined $last_death && !ref $_[0] && index($_[0], $last_death) == 0;
        $last_death = ref $_[0] ? undef : $_[0];

        $dap_raised_in = $sub;

        # Turning an exception object into text can run the program's code.
        $single = 0;
        $report->($_[0], do { package DB::Caller; (caller 1)[3] });
        @_      = ();
        $single = 1;
        goto &DB;
    };

    # Compiled after perl5db's END, so it runs just before that one. It runs
    # after the program's own, which can still change the exit code.
    eval q{END {
        $tell->("\x1eexit ", ($^O eq 'MSWin32' ? $? : $? & 255), "\n") if $$ == $process;
    }};

    my %reached = (
        '==' => sub { $_[0] == $_[1] },
        '>=' => sub { $_[0] >= $_[1] },
        '<=' => sub { $_[0] <= $_[1] },
        '>'  => sub { $_[0] > $_[1] },
        '<'  => sub { $_[0] < $_[1] },
        '%'  => sub { $_[0] % $_[1] == 0 },
    );

    # Perl only warns when code names a variable that the current sub cannot
    # see, and then uses an empty one.
    require warnings;
    my $closure_warnings = $warnings::Bits{closure};

    # Breakpoints the client wants, by source path, loaded or not (#1742).
    # `use`, `require` and `eval "require ..."` announce each file to
    # DB::postponed once it is compiled and before it runs.
    my (%wanted, %installed, %loaded_from);

    # A wanted breakpoint is [ID, LINE, CONDITION, [OPERATOR, COUNT], [TEXT,
    # CODE, TEXT, ...], hits so far]. All but the first two are optional, and
    # the debugger decides here whether such a breakpoint stops the program
    # (#8988, #8994, #9000). This maps a loaded file and line to its breakpoints.
    my %armed;
    my $decides = sub { grep { defined } @{ $_[0] }[2 .. 4] };

    # What Perl says about code that cannot run, without the place it ran in.
    my $explain = sub {
        my ($error) = @_;
        $error = eval { "$error" };
        $error = 'unknown error' unless defined $error && length $error;
        $error =~ s/ at \(eval \d+\).*? line \d+(?:, <[^>]*> (?:line|chunk) \d+)?//g;
        $error =~ s/\s*Execution of \(eval \d+\).* aborted due to compilation errors\.//s;
        $error =~ s/\s+/ /g;
        $error =~ s/^ | ?\.? $//g;
        utf8::encode($error) if utf8::is_utf8($error);
        substr $error, 0, 1000;
    };

    # Why this code does not compile, if so. Names that depend on the place in
    # the program are checked when the line is reached. Code can need a function
    # imported by its package or a newer feature, so any combination will do.
    my $refusal = sub {
        my ($code, @packages) = @_;
        my $error;
        local ($^P, $^W) = (0, 0);
        local $SIG{__WARN__} = sub { };
        for my $package (@packages) {
            for my $feature ('', q{use feature ':all';}) {
                eval qq{no strict; no warnings; $feature package $package; 0 and do {\n$code\n}; 1}
                    and return;
                $error = $@ unless defined $error;
            }
        }
        $explain->($error);
    };

    # Runs code as the current statement would: with its variables, `use strict`
    # and features. The program's own handlers don't see what goes wrong here.
    # An eval inside package DB uses the scope of the code being debugged. It has
    # to compile the code each time, because `my` variables can be new ones. The
    # strict and feature settings come from the code around `eval`, so there is a
    # sub for each combination of them.
    our ($dap_scope, $dap_code, $dap_ran, $dap_perldb);
    my (%scopes, $run);
    my $runner = q{package DB; sub {
        BEGIN {
            ($^H, ${^WARNING_BITS}) = @$DB::dap_scope[0, 1];
            %^H = %{ $DB::dap_scope->[2] || {} };
        }
        eval $DB::dap_code;
    }};
    my $evaluate = sub {
        my $code = shift;
        $dap_code = "(\$@, \$!, \$^E, \$,, \$/, \$\\, \$^W) = \@DB::saved; package $package;"
            . " \$^P = \$DB::dap_perldb; \$DB::dap_ran = 1; $code";
        undef $dap_ran;

        # Perl would keep the text of every check for the debugger to show.
        $dap_perldb = $^P;
        local $^P = $^P & ~0x402;
        &$run;
    };

    # Decides about the breakpoints on the current line. Returns whether to stop.
    my $decide = sub {
        my $breakpoints = $armed{$filename}{$line} or return 0;

        # The program must not notice that this ran.
        my @program = @saved;
        my $status  = $?;
        my @control = ($single, $trace, $^D);
        local $_ = $_;
        local $.;
        my $unavailable;
        local $SIG{__DIE__};
        local $SIG{__WARN__} = sub { $unavailable = $_[0] if $_[0] =~ /^Variable "[^"]+" is not available/ };

        # Don't stop inside functions that a condition calls.
        $^D &= ~$db_stop;
        my $depth = 0;
        {
            package DB::Caller;
            my @frame;
            while (@frame = caller $depth++) { last if $frame[3] eq 'DB::DB' }
            $DB::dap_scope = [$frame[8] | 0x100, $closure_warnings, $frame[10]];
        }
        my $hints = $dap_scope->[2] || {};
        $run = $scopes{ join "\0", $dap_scope->[0], map { ($_, defined $hints->{$_} ? $hints->{$_} : '') } sort keys %$hints }
            ||= eval $runner;
        my @hits;
        for my $breakpoint (@$breakpoints) {
            my ($id, undef, $condition, $count, $message) = @$breakpoint;
            if (defined $condition) {
                undef $unavailable;
                my $holds = $evaluate->(qq{(do {\n$condition\n}) ? 1 : 0}, @_);
                my $error = $holds ? undef : $@ || $unavailable;
                $tell->("DAP_BREAKPOINT ", $dap_ran ? 'failed' : 'rejected', " $id ", unpack('H*', $explain->($error)), "\n")
                    if $error && !$breakpoint->[6]++;
                next unless $holds;
            }
            my $hits = ++$breakpoint->[5];
            next if $count && !$reached{ $count->[0] }->($hits, $count->[1]);
            if (!$message) {
                push @hits, $id;
                next;
            }
            my $text = '';
            for my $part (0 .. @$message - 1) {
                if ($part % 2 == 0) {
                    $text .= $message->[$part];
                    next;
                }
                undef $unavailable;
                my $value = $evaluate->(qq{join ' ', map { defined \$_ ? "\$_" : 'undef' } do {\n$message->[$part]\n}}, @_);
                my $error = defined $value ? $unavailable : $@;
                if ($error) {
                    $text .= '<error: ' . $explain->($error) . '>';
                    next;
                }

                # Text the program did not decode is usually UTF-8 already.
                utf8::encode($value) if utf8::is_utf8($value) || !utf8::decode(my $copy = $value);
                $text .= $value;
            }
            $tell->("DAP_BREAKPOINT log $id ", unpack('H*', substr $text, 0, 65536), "\n");
        }
        $tell->("DAP_BREAKPOINT hit @hits\n") if @hits;
        $? = $status;
        ($single, $trace, $^D) = @control;
        @saved = @program;
        ($,, $/, $\, $^W) = ('', "\n", '', 0);
        scalar @hits;
    };

    # For use where perl5db evaluates code. It saves the program's variables again.
    *dap_hit = sub {
        my $stop = &$decide;
        ($@, $!, $^E, $,, $/, $\, $^W) = @saved;
        $stop;
    };

    # perl5db compiles its stop condition at each arrival. Go around that where
    # it has a function for it (Perl 5.18 and later).
    my $stops = 'package DB; &dap_hit';
    if (my $original = defined &_DB__determine_if_we_should_break && \&_DB__determine_if_we_should_break) {
        no warnings 'redefine';
        *_DB__determine_if_we_should_break = sub {
            goto &$original if ($dbline{$line} || '') ne $stops;
            $signal |= 1 if &$decide;
        };
    }

    # Perl stops at the first statement before it looks at breakpoints. Decide
    # about those now, then stop here as usual or run on.
    *dap_start = sub {
        if (&dap_hit) {
            (my $text = "$dbline[$line]") =~ s/[\r\n]*\z//;
            $tell->("${package}::($filename:$line):\t$text\n");
        }
        else {
            unshift @typeahead, 'c';
        }
    };
    my $is_source = sub {
        my ($file, $path) = @_;
        $file = "$loaded_from{$file}/$file" if exists $loaded_from{$file};
        return 1 if $file eq $path;
        my @file = stat $file or return 0;
        my @path = stat $path or return 0;
        return $file[0] == $path[0] && $file[1] eq $path[1] if $file[1] && $path[1];

        # Perl before 5.34 has no file ids on Windows.
        my ($one, $two) = map {
            my $name = eval { Cwd::realpath($_) };
            $name = $_ unless defined $name;
            $name =~ tr{\\}{/};
            lc $name;
        } $file, $path;
        return $one eq $two;
    };
    my $install = sub {
        my ($file, $path, $is_loading) = @_;
        my @text;

        # The program's last-read handle, which its warnings also name.
        local $.;
        if (open(my $source, '<:raw', $path)) {
            local $/ = "\n";
            @text = ('', <$source>);
        }
        local *dbline = $main::{"_<$file"};
        for my $breakpoint (@{ $wanted{$path} }) {
            my ($id, $line, $condition, undef, $message) = @$breakpoint;

            # The program may have loaded an older version of the file.
            my ($loaded, $now) = map {
                my $text = defined $_ ? "$_" : '';
                utf8::encode($text) if utf8::is_utf8($text);
                $text =~ s/^\xef\xbb\xbf//;
                $text =~ s/[\r\n]+\z//;
                $text;
            } $dbline[$line], $text[$line];
            my $state = $loaded ne $now ? 'changed' : $dbline[$line] == 0 ? 'unbreakable' : 'set';
            my $reason = '';
            my @code   = $message ? @$message[grep { $_ % 2 } 0 .. @$message - 1] : ();
            push @code, $condition if defined $condition;

            # Perl can crash when `eval` runs here while it still loads a file.
            if ($state eq 'set' && @code && !$is_loading) {
                my %seen;
                my @packages = grep { !$seen{$_}++ } 'main',
                    map { defined $_ && /^\s*(?:package|class)\s+([A-Za-z_][\w:]*)/ ? $1 : () } @dbline;
                for (@code) {
                    my $error = $refusal->($_, @packages);
                    ($state, $reason) = ('invalid', ' ' . unpack 'H*', $error) if defined $error;
                }
            }
            if ($state eq 'set') {
                my $here = $armed{$file}{$line} ||= [];
                @$here = ((grep { $_ != $breakpoint } @$here), $breakpoint);
                break_on_filename_line($file, $line, (grep { $decides->($_) } @$here) ? $stops : 1);
                push @{ $installed{$path} }, [$file, $line, $breakpoint];
            }
            print OUT "DAP_BREAKPOINT $id $line $state ", unpack('H*', $file), "$reason\n";
        }
    };
    # Replaces all breakpoints of one source.
    *dap_breakpoints = sub {
        my ($path, @breakpoints) = @_;
        $path = pack 'H*', $path;
        local ($@, $!, $_, $,, $\);
        local $SIG{__DIE__};
        for (@{ delete $installed{$path} || [] }) {
            my ($file, $line, $breakpoint) = @$_;
            my $here = $armed{$file}{$line};
            @$here = grep { $_ != $breakpoint } @$here;
            next if @$here;
            local *dbline     = $main::{"_<$file"};
            local $filename   = $file;
            delete_breakpoint($line) if $dbline[$line] != 0 && defined $dbline{$line};
        }

        # The client sends all breakpoints of a source to change one of them.
        # The others keep their hit counts.
        my $same = sub {
            my (undef, $line, $condition, $count, $message) = @{ $_[0] };
            join "\0", $line, map { defined $_ ? "=$_" : '' } $condition, map { $_ ? join("\0", @$_) : undef } $count, $message;
        };
        my %hits;
        push @{ $hits{ $same->($_) } }, $_->[5] for @{ delete $wanted{$path} || [] };
        if (@breakpoints) {
            for my $breakpoint (@breakpoints) {
                $_ = pack 'H*', $_ for grep { defined } $breakpoint->[2], @{ $breakpoint->[4] || [] };
                $breakpoint->[5] = shift @{ $hits{ $same->($breakpoint) } || [] };
            }
            $wanted{$path} = \@breakpoints;
            for my $file (map { substr $_, 2 } grep { /^_</ } keys %main::) {
                $install->($file, $path) if $is_source->($file, $path);
            }
        }
        print OUT "DAP_BREAKPOINT done\n";
    };
    my $postponed = \&postponed;
    local $^W = 0;
    *postponed = sub {
        if (ref \$_[0] eq 'GLOB') {
            local ($@, $!, $_, $,, $\);
            local $SIG{__DIE__};
            my $file = ${ *{ $_[0] }{SCALAR} };
            $file =~ s/^_<//;

            # The program may change directory later.
            $loaded_from{$file} = Cwd::getcwd() unless $file =~ m{^(?:[/\\]|[A-Za-z]:)};
            for my $path (keys %wanted) {
                $install->($file, $path, 1) if $is_source->($file, $path);
            }
        }
        goto &$postponed;
    };
}
"#;
/// What perl5db prints when the program has ended.
pub(super) const PROGRAM_END: &str = "Debugged program terminated";
const LABEL_LEAD: u8 = 0x1e;
const READ_CHUNK_BYTES: usize = 16 * 1024;
/// How long the stderr reader tolerates a stdout reader that makes no progress.
const STDOUT_STALL_LIMIT: Duration = Duration::from_millis(500);

/// The per-session label separating debugger text from program output.
#[derive(Clone)]
pub(super) struct OutputLabel(String);

impl OutputLabel {
    pub(super) fn new() -> Result<Self, String> {
        let mut bytes = [0_u8; 16];
        getrandom::fill(&mut bytes)
            .map_err(|error| format!("Cannot create a debug session label: {error}"))?;
        Ok(Self(bytes.iter().map(|byte| format!("{byte:02x}")).collect()))
    }

    /// Value for the child's `PERL5DB`: load perl5db with its output labelled.
    pub(super) fn perl5db_env(&self) -> String {
        // perl compiles this text as line 0 of the program, so it must stay on
        // one line to leave the program's line numbers alone.
        PRELUDE
            .lines()
            .map(|line| if line.trim_start().starts_with('#') { "" } else { line })
            .map(|line| line.split_once("    #").map_or(line, |(code, _)| code).trim())
            .filter(|line| !line.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
            .replace("@LABEL@", &self.0)
            .replace("@PROGRAM_END@", PROGRAM_END)
    }

    fn token(&self) -> Vec<u8> {
        let mut token = vec![LABEL_LEAD];
        token.extend_from_slice(self.0.as_bytes());
        token
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Piece {
    Program(Vec<u8>),
    Debugger(Vec<u8>),
    FrameStart(u64),
    FrameEnd,
    StdoutMark(u64),
    /// The mark written once the program has ended.
    StdoutEnd(u64),
}

enum LabelMatch {
    Complete { kind: u8, count: u64, length: usize },
    NeedMore,
    No,
}

/// Splits one pipe's bytes at the session label. Holds back at most one
/// incomplete label.
struct LabelScanner {
    /// `None` for an unlabelled session: every byte is program output.
    token: Option<Vec<u8>>,
    held: Vec<u8>,
    in_frame: bool,
}

impl LabelScanner {
    fn new(label: Option<&OutputLabel>) -> Self {
        Self { token: label.map(OutputLabel::token), held: Vec::new(), in_frame: false }
    }

    fn text(&self, bytes: &[u8]) -> Piece {
        if self.in_frame { Piece::Debugger(bytes.to_vec()) } else { Piece::Program(bytes.to_vec()) }
    }

    fn match_label(token: &[u8], bytes: &[u8]) -> LabelMatch {
        let Some(rest) = bytes.strip_prefix(token) else {
            return if token.starts_with(bytes) { LabelMatch::NeedMore } else { LabelMatch::No };
        };
        let Some((kind, rest)) = rest.split_first() else {
            return LabelMatch::NeedMore;
        };
        let digits = rest.iter().take_while(|byte| byte.is_ascii_digit()).count();
        if !matches!(kind, b'B' | b'E' | b'S' | b'F') || digits > 20 {
            return LabelMatch::No;
        }
        match rest.get(digits) {
            None => LabelMatch::NeedMore,
            Some(b';') => {
                let count = rest
                    .get(..digits)
                    .and_then(|digits| std::str::from_utf8(digits).ok())
                    .and_then(|digits| digits.parse().ok());
                count.map_or(LabelMatch::No, |count| LabelMatch::Complete {
                    kind: *kind,
                    count,
                    length: token.len() + digits + 2,
                })
            }
            Some(_) => LabelMatch::No,
        }
    }

    fn push(&mut self, bytes: &[u8], pieces: &mut VecDeque<Piece>) {
        let Some(token) = self.token.clone() else {
            pieces.push_back(Piece::Program(bytes.to_vec()));
            return;
        };
        let mut data = std::mem::take(&mut self.held);
        data.extend_from_slice(bytes);
        let mut rest = data.as_slice();
        let mut from = 0;
        while let Some(offset) =
            rest.get(from..).and_then(|tail| tail.iter().position(|byte| *byte == LABEL_LEAD))
        {
            let at = from + offset;
            let (before, candidate) = rest.split_at(at);
            match Self::match_label(&token, candidate) {
                LabelMatch::No => from = at + 1,
                LabelMatch::NeedMore => {
                    self.held = candidate.to_vec();
                    rest = before;
                    break;
                }
                LabelMatch::Complete { kind, count, length } => {
                    if !before.is_empty() {
                        pieces.push_back(self.text(before));
                    }
                    pieces.push_back(match kind {
                        b'B' => {
                            self.in_frame = true;
                            Piece::FrameStart(count)
                        }
                        b'E' => {
                            self.in_frame = false;
                            Piece::FrameEnd
                        }
                        b'F' => Piece::StdoutEnd(count),
                        _ => Piece::StdoutMark(count),
                    });
                    rest = candidate.get(length..).unwrap_or_default();
                    from = 0;
                }
            }
        }
        if !rest.is_empty() {
            pieces.push_back(self.text(rest));
        }
    }

    /// The pipe ended: an incomplete label was ordinary text after all.
    fn finish(&mut self, pieces: &mut VecDeque<Piece>) {
        let held = std::mem::take(&mut self.held);
        if !held.is_empty() {
            pieces.push_back(self.text(&held));
        }
    }
}

/// Decodes a byte stream as UTF-8 without splitting a character that spans two
/// reads. Bytes that are not UTF-8 become U+FFFD.
struct StreamDecoder {
    carry: Vec<u8>,
    /// Perl on Windows writes each newline as CR LF; send the newline.
    crlf: bool,
}

impl StreamDecoder {
    fn new() -> Self {
        Self { carry: Vec::new(), crlf: cfg!(windows) }
    }

    fn push(&mut self, bytes: &[u8]) -> String {
        let mut data = std::mem::take(&mut self.carry);
        data.extend_from_slice(bytes);
        // Only an unfinished character at the very end is worth waiting for.
        let tail = data.utf8_chunks().last().map_or(0, |chunk| {
            let invalid = chunk.invalid();
            let unfinished = std::str::from_utf8(invalid)
                .is_err_and(|error| error.error_len().is_none() && !invalid.is_empty());
            if unfinished { invalid.len() } else { 0 }
        });
        let tail = if self.crlf && data.ends_with(b"\r") { 1 } else { tail };
        self.carry = data.split_off(data.len() - tail);
        let text = String::from_utf8_lossy(&data);
        if self.crlf { text.replace("\r\n", "\n") } else { text.into_owned() }
    }

    fn finish(&mut self) -> String {
        String::from_utf8_lossy(&std::mem::take(&mut self.carry)).into_owned()
    }
}

/// Sends program output to the client, waiting for queue room.
pub(super) struct OutputForwarder {
    sender: Option<EventSender>,
    seq: Arc<Mutex<i64>>,
    category: &'static str,
    decoder: StreamDecoder,
    is_stale: Box<dyn Fn() -> bool + Send>,
}

impl OutputForwarder {
    pub(super) fn new(
        sender: Option<EventSender>,
        seq: Arc<Mutex<i64>>,
        category: &'static str,
        is_stale: Box<dyn Fn() -> bool + Send>,
    ) -> Self {
        Self { sender, seq, category, decoder: StreamDecoder::new(), is_stale }
    }

    /// Returns `false` once nobody is left to receive output.
    fn send_text(&self, text: &str) -> bool {
        let Some(sender) = self.sender.as_ref() else {
            return true;
        };
        if text.is_empty() {
            return true;
        }
        let body = json!({ "category": self.category, "output": text });
        match sender.send_output_waiting(&self.seq, &body, &*self.is_stale) {
            OutputDispatch::Sent => true,
            OutputDispatch::Stale | OutputDispatch::Disconnected => false,
        }
    }

    fn send(&mut self, bytes: &[u8]) -> bool {
        let text = self.decoder.push(bytes);
        self.send_text(&text)
    }

    fn finish(&mut self) -> bool {
        let text = self.decoder.finish();
        self.send_text(&text)
    }
}

#[derive(Default)]
struct StdoutState {
    mark: u64,
    /// Changes whenever the stdout reader gets anything done.
    progress: u64,
    /// Waiting for the client to take output. Not a stall: the program and
    /// everything else that reports to the client is waiting as well.
    sending: bool,
    /// The last debugger print that the stderr reader is done with.
    handled_print: u64,
    /// The stdout reader stopped, or was given up on.
    finished: bool,
}

/// How far each reader has got, for the other to wait on. The debugger marks
/// stdout before each of its prints, which gives the two pipes one order.
#[derive(Clone, Default)]
pub(super) struct StdoutProgress(Arc<(Mutex<StdoutState>, Condvar)>);

impl StdoutProgress {
    fn update(&self, change: impl FnOnce(&mut StdoutState)) {
        let mut state = lock_or_recover(&self.0.0, "stdout_progress");
        change(&mut state);
        state.progress = state.progress.wrapping_add(1);
        self.0.1.notify_all();
    }

    fn is_finished(&self) -> bool {
        lock_or_recover(&self.0.0, "stdout_progress").finished
    }

    pub(super) fn finish(&self) {
        self.update(|state| state.finished = true);
    }

    /// Wait until `done`, or until the stdout reader stops making progress.
    /// Returns whether `done` was reached.
    fn wait_until(&self, done: impl Fn(&StdoutState) -> bool) -> bool {
        let mut state = lock_or_recover(&self.0.0, "stdout_progress");
        loop {
            if state.finished || done(&state) {
                return true;
            }
            let seen = state.progress;
            let (next, wait) = match self.0.1.wait_timeout(state, STDOUT_STALL_LIMIT) {
                Ok(result) => result,
                Err(poisoned) => poisoned.into_inner(),
            };
            state = next;
            if wait.timed_out() && state.progress == seen && !state.sending {
                return state.finished || done(&state);
            }
        }
    }

    fn wait_for_mark(&self, mark: u64) {
        if !self.wait_until(|state| state.mark >= mark) {
            tracing::warn!(mark, "Program output is not being read; continuing without it");
        }
    }

    /// The stderr reader has passed on everything up to this debugger print.
    fn set_handled_print(&self, print: u64) {
        let mut state = lock_or_recover(&self.0.0, "stdout_progress");
        if state.handled_print < print {
            state.handled_print = print;
            self.0.1.notify_all();
        }
    }

    /// Wait before sending output that the program wrote after this debugger
    /// print, such as a log message. When the client is slow, give up.
    fn wait_for_print(&self, print: u64) {
        let state = lock_or_recover(&self.0.0, "stdout_progress");
        // Keep the lock no longer than the wait itself.
        drop(self.0.1.wait_timeout_while(state, STDOUT_STALL_LIMIT, |state| {
            !state.finished && state.handled_print < print
        }));
    }

    /// stderr has ended. Take what stdout still holds, but don't wait on a
    /// background process that inherited the pipe and stays silent.
    pub(super) fn wait_for_end(&self) {
        self.set_handled_print(u64::MAX);
        self.wait_until(|_| false);
        self.finish();
    }
}

/// Read the program's stdout until it ends, sending it on as it arrives.
pub(super) fn forward_stdout(
    mut stdout: impl Read,
    label: Option<&OutputLabel>,
    mut forwarder: OutputForwarder,
    progress: &StdoutProgress,
) {
    let mut scanner = LabelScanner::new(label);
    let mut pieces = VecDeque::new();
    let mut chunk = vec![0_u8; READ_CHUNK_BYTES];
    let mut print_before = 0;
    'read: loop {
        let length = match stdout.read(&mut chunk) {
            Ok(length) => length,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => {
                tracing::warn!(%error, "Error reading program stdout");
                0
            }
        };
        if length == 0 {
            scanner.finish(&mut pieces);
        } else {
            scanner.push(chunk.get(..length).unwrap_or_default(), &mut pieces);
        }
        for piece in pieces.drain(..) {
            match piece {
                Piece::Program(bytes) | Piece::Debugger(bytes) => {
                    if progress.is_finished() {
                        break 'read;
                    }
                    progress.wait_for_print(std::mem::take(&mut print_before));
                    progress.update(|state| state.sending = true);
                    let sent = forwarder.send(&bytes);
                    progress.update(|state| state.sending = false);
                    if !sent {
                        break 'read;
                    }
                }
                Piece::StdoutMark(mark) => {
                    print_before = mark;
                    progress.update(|state| state.mark = state.mark.max(mark));
                }
                Piece::StdoutEnd(mark) => {
                    if progress.is_finished() {
                        break 'read;
                    }
                    progress.wait_for_print(std::mem::replace(&mut print_before, mark));
                    progress.update(|state| state.sending = true);
                    let sent = forwarder.finish();
                    progress.update(|state| {
                        state.sending = false;
                        state.mark = state.mark.max(mark);
                    });
                    if !sent {
                        break 'read;
                    }
                }
                Piece::FrameStart(_) | Piece::FrameEnd => {}
            }
        }
        if length == 0 {
            if !progress.is_finished() {
                forwarder.finish();
            }
            break;
        }
    }
    progress.finish();
}

/// One record from a session's stderr.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum StderrRecord {
    /// A line or an unterminated prompt printed by perl5db.
    Debugger,
    /// The client is gone, or the session was replaced.
    Abandoned,
    End,
}

/// Reads a labelled stderr pipe: sends program text on, returns debugger text.
pub(super) struct LabelledStderr {
    pipe: Box<dyn Read + Send>,
    scanner: LabelScanner,
    pieces: VecDeque<Piece>,
    forwarder: OutputForwarder,
    stdout: StdoutProgress,
    chunk: Vec<u8>,
    debugger_text: Vec<u8>,
    /// Everything in `debugger_text` came from complete prints, so an
    /// unterminated prompt there is not the start of a longer line.
    at_frame_end: bool,
    /// The number of the latest debugger print.
    print: u64,
    ended: bool,
}

impl Drop for LabelledStderr {
    fn drop(&mut self) {
        self.stdout.set_handled_print(u64::MAX);
    }
}

impl LabelledStderr {
    pub(super) fn new(
        pipe: Box<dyn Read + Send>,
        label: &OutputLabel,
        forwarder: OutputForwarder,
        stdout: StdoutProgress,
    ) -> Self {
        Self {
            pipe,
            scanner: LabelScanner::new(Some(label)),
            pieces: VecDeque::new(),
            forwarder,
            stdout,
            chunk: vec![0_u8; READ_CHUNK_BYTES],
            debugger_text: Vec::new(),
            at_frame_end: false,
            print: 0,
            ended: false,
        }
    }

    pub(super) fn next_record(
        &mut self,
        line: &mut String,
        allow_unterminated_prompt: bool,
    ) -> std::io::Result<StderrRecord> {
        loop {
            if let Some(end) = self.debugger_text.iter().position(|byte| *byte == b'\n') {
                let rest = self.debugger_text.split_off(end + 1);
                set_line(line, &std::mem::replace(&mut self.debugger_text, rest));
                if line.starts_with(PROGRAM_END) && !self.forwarder.finish() {
                    return Ok(StderrRecord::Abandoned);
                }
                return Ok(StderrRecord::Debugger);
            }
            if allow_unterminated_prompt
                && self.at_frame_end
                && is_strict_prompt_candidate(&self.debugger_text)
            {
                set_line(line, &std::mem::take(&mut self.debugger_text));
                return Ok(StderrRecord::Debugger);
            }
            if let Some(piece) = self.pieces.pop_front() {
                if !self.take_piece(piece) {
                    return Ok(StderrRecord::Abandoned);
                }
                continue;
            }
            if self.ended {
                if !self.debugger_text.is_empty() {
                    set_line(line, &std::mem::take(&mut self.debugger_text));
                    return Ok(StderrRecord::Debugger);
                }
                self.forwarder.finish();
                self.stdout.wait_for_end();
                return Ok(StderrRecord::End);
            }
            self.fill()?;
        }
    }

    fn fill(&mut self) -> std::io::Result<()> {
        let length = loop {
            match self.pipe.read(&mut self.chunk) {
                Ok(length) => break length,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) => {
                    self.stdout.wait_for_end();
                    return Err(error);
                }
            }
        };
        if length > 0 {
            self.scanner.push(self.chunk.get(..length).unwrap_or_default(), &mut self.pieces);
            return Ok(());
        }
        self.ended = true;
        self.scanner.finish(&mut self.pieces);
        Ok(())
    }

    /// Returns `false` when nobody is left to receive program output.
    fn take_piece(&mut self, piece: Piece) -> bool {
        match piece {
            Piece::Program(bytes) => return self.forwarder.send(&bytes),
            Piece::Debugger(bytes) => {
                self.at_frame_end = false;
                self.debugger_text.extend_from_slice(&bytes);
            }
            Piece::FrameStart(count) => {
                if count > 0 {
                    self.print = count;
                    self.stdout.wait_for_mark(count);
                }
            }
            Piece::FrameEnd => {
                self.at_frame_end = true;
                // The caller got every line of it before this piece was taken.
                self.stdout.set_handled_print(self.print);
            }
            Piece::StdoutMark(_) | Piece::StdoutEnd(_) => {}
        }
        true
    }
}

fn set_line(line: &mut String, bytes: &[u8]) {
    line.clear();
    line.push_str(&String::from_utf8_lossy(bytes));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn label() -> OutputLabel {
        OutputLabel("0123abcd".to_string())
    }

    fn scan(chunks: &[&[u8]]) -> Vec<Piece> {
        let mut scanner = LabelScanner::new(Some(&label()));
        let mut pieces = VecDeque::new();
        for chunk in chunks {
            scanner.push(chunk, &mut pieces);
        }
        scanner.finish(&mut pieces);
        // Join neighbouring text, which depends only on how reads were split.
        let mut joined: Vec<Piece> = Vec::new();
        for piece in pieces {
            match (joined.last_mut(), piece) {
                (Some(Piece::Program(text)), Piece::Program(more))
                | (Some(Piece::Debugger(text)), Piece::Debugger(more)) => text.extend(more),
                (_, piece) => joined.push(piece),
            }
        }
        joined
    }

    #[test]
    fn labels_are_found_however_the_reads_are_split() {
        // Includes a lone lead byte, a wrong label and an unknown kind.
        let stream = b"a\x1eb\x1e0123abcdB7;  DB<1> \x1e0123abcdE0;\x1e0123abcX\x1e0123abcdQ1;z";
        let expected = vec![
            Piece::Program(b"a\x1eb".to_vec()),
            Piece::FrameStart(7),
            Piece::Debugger(b"  DB<1> ".to_vec()),
            Piece::FrameEnd,
            Piece::Program(b"\x1e0123abcX\x1e0123abcdQ1;z".to_vec()),
        ];
        assert_eq!(scan(&[stream]), expected);
        for split in 0..stream.len() {
            let (head, tail) = stream.split_at(split);
            assert_eq!(scan(&[head, tail]), expected, "split at {split}");
        }
        let bytes: Vec<&[u8]> = stream.chunks(1).collect();
        assert_eq!(scan(&bytes), expected);
    }

    #[test]
    fn an_unfinished_label_at_the_end_is_text() {
        assert_eq!(scan(&[b"a\x1e0123"]), vec![Piece::Program(b"a\x1e0123".to_vec())]);
    }

    #[test]
    fn decoder_keeps_split_characters_and_replaces_invalid_bytes() {
        let mut decoder = StreamDecoder { carry: Vec::new(), crlf: false };
        assert_eq!(decoder.push(b"a\r\n"), "a\r\n");
        assert_eq!(decoder.push(b"\xe2\x98"), "");
        assert_eq!(decoder.push(b"\x83 \xe9 \xc3"), "\u{2603} \u{fffd} ");
        assert_eq!(decoder.push(b"x"), "\u{fffd}x");
        assert_eq!(decoder.push(b"\xf0\x9f"), "");
        assert_eq!(decoder.finish(), "\u{fffd}");
    }

    #[test]
    fn decoder_turns_windows_newlines_into_newlines() {
        let mut decoder = StreamDecoder { carry: Vec::new(), crlf: true };
        assert_eq!(decoder.push(b"a\r\nb\rc\r"), "a\nb\rc");
        assert_eq!(decoder.push(b"\nd\r"), "\nd");
        assert_eq!(decoder.finish(), "\r");
    }

    #[test]
    fn the_prelude_is_one_line_without_comments() {
        let text = label().perl5db_env();
        assert!(!text.contains('\n') && !text.contains('#'), "{text}");
        assert!(text.contains("\"\\x1e0123abcd\""), "{text}");
    }

    #[test]
    fn output_after_a_debugger_print_waits_until_it_is_handled() {
        let progress = StdoutProgress::default();
        std::thread::scope(|scope| {
            let handled = scope.spawn(|| {
                progress.wait_for_print(2);
                lock_or_recover(&progress.0.0, "stdout_progress").handled_print
            });
            progress.set_handled_print(1);
            progress.set_handled_print(2);
            assert!(handled.join().is_ok_and(|print| print >= 2));
        });

        // A slow client delays the output but cannot stop it.
        let start = Instant::now();
        progress.wait_for_print(3);
        assert!(start.elapsed() >= STDOUT_STALL_LIMIT / 2);
        progress.finish();
        let start = Instant::now();
        progress.wait_for_print(4);
        assert!(start.elapsed() < STDOUT_STALL_LIMIT);
    }

    #[test]
    fn waiting_for_stdout_ends_when_it_is_reached_or_stalls() {
        let progress = StdoutProgress::default();
        progress.update(|state| state.mark = 3);
        let start = Instant::now();
        progress.wait_for_mark(3);
        assert!(start.elapsed() < STDOUT_STALL_LIMIT, "mark 3 was already reached");

        // Nothing reports progress: give up instead of hanging the session.
        progress.wait_for_mark(4);
        // Windows timers can fire a little early.
        assert!(start.elapsed() >= STDOUT_STALL_LIMIT / 2);

        // Waiting for the client is not a stall.
        progress.update(|state| state.sending = true);
        let other = progress.clone();
        let start = Instant::now();
        let waiter = std::thread::spawn(move || other.wait_until(|state| state.mark >= 5));
        std::thread::sleep(STDOUT_STALL_LIMIT * 2);
        progress.update(|state| state.mark = 5);
        assert!(matches!(waiter.join(), Ok(true)));
        assert!(start.elapsed() > STDOUT_STALL_LIMIT);
    }

    /// Text outside a label is the program's, even where it looks like a prompt.
    #[test]
    fn records_carry_their_origin() -> std::io::Result<()> {
        let stream: &[u8] =
            b"DB<9> \n\x1e0123abcdB0;main::(x:1):\t1\n\x1e0123abcdE0;half\x1e0123abcdB0;  DB<1> \x1e0123abcdE0;";
        let progress = StdoutProgress::default();
        progress.finish();
        let forwarder =
            OutputForwarder::new(None, Arc::new(Mutex::new(0)), "stderr", Box::new(|| false));
        let mut stderr = LabelledStderr::new(Box::new(stream), &label(), forwarder, progress);
        let mut line = String::new();
        let mut records = Vec::new();
        loop {
            match stderr.next_record(&mut line, true)? {
                StderrRecord::End => break,
                origin => records.push((origin, line.clone())),
            }
        }
        assert_eq!(
            records,
            [
                (StderrRecord::Debugger, "main::(x:1):\t1\n".to_string()),
                (StderrRecord::Debugger, "  DB<1> ".to_string()),
            ]
        );
        Ok(())
    }
}
