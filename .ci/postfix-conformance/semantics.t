#!/usr/bin/env perl
use strict;
use warnings;
use Test::More;

# Keep the spelling visible to perl's parser. Only fixture-owned literals are
# substituted. A syntax failure is distinct from a run-time transfer failure.
sub compile_sub {
    my ($source) = @_;
    my $sub = eval "sub { $source }";
    die "could not compile [$source]: $@" unless $sub;
    return $sub;
}

my @events;
my @predicates;
my @items;
sub context_name {
    my ($context) = @_;
    return !defined($context) ? 'void' : $context ? 'list' : 'scalar';
}
sub predicate {
    push @events, 'P:' . context_name(wantarray);
    die "predicate exhausted" unless @predicates;
    return shift @predicates;
}
sub items {
    push @events, 'I:' . context_name(wantarray);
    return @items;
}
sub body {
    push @events, 'B:' . context_name(wantarray);
    return ('first', 'last');
}

# Exercise the same final statement from three actual call sites. A trailing
# constant is a separate non-final statement control.
sub check_context {
    my ($source, $inputs, $order) = @_;
    for my $caller (qw(void scalar list nonfinal)) {
        my $run = compile_sub($source . ($caller eq 'nonfinal' ? '; 1' : ''));
        @events = ();
        @predicates = @$inputs;
        if ($caller eq 'void') {
            $run->();
        } elsif ($caller eq 'scalar') {
            my $value = $run->();
        } else {
            my @values = $run->();
        }
        my $body_context = $caller eq 'nonfinal' ? 'void' : $caller;
        my %event = (P => 'P:scalar', I => 'I:list',
                     B => "B:$body_context", V => 'B:void');
        is_deeply(\@events, [map { $event{$_} } split //, $order],
                  "$source; $caller call");
    }
}

check_context('body() if predicate()',     [1], 'PB');
check_context('body() if predicate()',     [0], 'P');
check_context('body() unless predicate()', [1], 'P');
check_context('body() unless predicate()', [0], 'PB');
for my $kw (qw(while until)) {
    my ($go, $stop) = $kw eq 'while' ? (1, 0) : (0, 1);
    check_context("body() $kw predicate()", [$go, $go, $stop], 'PBPBP');
    check_context("body() $kw predicate()", [$stop], 'P');
    check_context("do { body() } $kw predicate()", [$go, $stop], 'BPBP');
    check_context("do { body() } $kw predicate()", [$stop], 'BP');
}
for my $kw (qw(for foreach)) {
    @items = ('a', 'b');
    check_context("body() $kw items()", [], 'IVV');
    @items = ();
    check_context("body() $kw items()", [], 'I');
}

# An enclosing single-iteration loop distinguishes re-entry, advance, and
# exit. Only the first visit transfers. 'tail' would be observable on fallthrough.
my %outer = (next => 'outer body continue end', last => 'outer body end',
             redo => 'outer body outer body tail after continue end');
my %outer_from_iterator = (next => 'outer body1 continue end',
                           last => 'outer body1 end',
                           redo => 'outer body1 outer body1 tail body2 tail after continue end');
my %iterator = (next => 'outer body1 body2 tail after continue end',
                last => 'outer body1 after continue end',
                redo => 'outer body1 body1 tail body2 tail after continue end');

for my $kw (qw(if unless while until for foreach)) {
    my $iterates = $kw eq 'for' || $kw eq 'foreach';
    # do BLOCK while/until runs once on the stopping predicate.
    my $input = $iterates ? '(1, 2)' : ($kw eq 'if' || $kw eq 'until') ? '1' : '0';
    for my $verb (qw(next last redo)) {
        for my $target ('', 'OUTER', 'SELF') {
            my $mark = $iterates ? '"body$_"' : '"body"';
            my $source = <<"END_SOURCE";
no warnings 'exiting'; # SELF may deliberately fail to resolve.
my (\$events) = \@_;
my \$visited = 0;
OUTER: for my \$i (1) {
    push \@\$events, 'outer';
    SELF: do {
        push \@\$events, $mark;
        $verb $target unless \$visited++;
        push \@\$events, 'tail';
    } $kw $input;
    push \@\$events, 'after';
} continue {
    push \@\$events, 'continue';
}
push \@\$events, 'end';
END_SOURCE
            my $run = compile_sub($source);
            my @seen;
            eval { $run->(\@seen) };
            my $error = $@;
            my $name = "$kw with $verb " . ($target || '(nearest)');
            if ($target eq 'SELF' && !$iterates) {
                like($error, qr/Label not found for "\Q$verb SELF\E"/,
                     "$name compiles but fails to resolve at run time");
                is_deeply(\@seen, [qw(outer body)], "$name stops at transfer");
            } else {
                my $expected = !$iterates ? $outer{$verb}
                    : $target eq 'OUTER' ? $outer_from_iterator{$verb}
                    : $iterator{$verb};
                is($error, '', "$name resolves");
                is_deeply(\@seen, [split ' ', $expected], "$name destination");
            }
        }
    }
}

# Call these outside all enclosing loops so a stray unlabelled transfer cannot
# bind to the test harness. The bounded guard would stop a spurious inner loop.
sub outside_loop {
    my ($kw, $input, $verb) = @_;
    my $run = compile_sub("no warnings 'exiting'; my \$n = 0; $verb $kw ($input)");
    eval { $run->() };
    like($@, qr/Can't "\Q$verb\E" outside a loop block/, "$verb $kw has no target");
}
sub outside_cases {
    my ($kw, $input) = @_;
    outside_loop($kw, $input, 'next');
    outside_loop($kw, $input, 'last');
    outside_loop($kw, $input, 'redo');
}
outside_cases('if', '1');
outside_cases('unless', '0');
outside_cases('while', '$n++ < 2');
outside_cases('until', '$n++ >= 2');

for my $kw (qw(if unless while until for foreach)) {
    my $iterates = $kw eq 'for' || $kw eq 'foreach';
    for my $exit ('normal', 'return', 'die') {
        my $input = $iterates ? q{@{(do { push @$seen, 'iterable'; $items })}}
                              : 'predicate()';
        my $transfer = { normal => '', return => 'return "early";',
                         die => 'die "early\n";' }->{$exit};
        my $run = compile_sub(<<"END_EXIT");
my (\$items, \$seen) = \@_;
do {
    push \@\$seen, \$_;
    \$_ = uc \$_;
    $transfer
} $kw $input;
push \@\$seen, 'after';
return 'normal';
END_EXIT
        local $_ = 'ambient';
        my @values = ('a', 'b');
        @events = ();
        @predicates = ($kw eq 'if' || $kw eq 'until' ? 1 : 0);
        my $result = eval { $run->(\@values, \@events) };
        my $error = $@;
        my $normal = $exit eq 'normal';
        my @expected = $iterates ? ('iterable', $normal ? qw(a b) : 'a') : 'ambient';
        unshift @expected, 'P:scalar' if $kw eq 'if' || $kw eq 'unless';
        push @expected, 'P:scalar' if $normal && ($kw eq 'while' || $kw eq 'until');
        push @expected, 'after' if $normal;
        is_deeply(\@events, \@expected, "$kw $exit effect order");
        is_deeply(\@values, $iterates ? ['A', $normal ? 'B' : 'b'] : ['a','b'],
                  "$kw $exit source writes");
        is($_, $iterates ? 'ambient' : 'AMBIENT', "$kw $exit ambient topic");
        is($result, $exit eq 'die' ? undef : $normal ? 'normal' : 'early',
           "$kw $exit subroutine result");
        is($error, $exit eq 'die' ? "early\n" : '', "$kw $exit exception");
    }
}

# A terminal simple statement tests before its first execution. The do BLOCK
# cases above exit before any predicate, even when the predicate has effects.
for my $kw (qw(while until)) {
    for my $exit ('return', 'die') {
        my $run = compile_sub("$exit body() $kw predicate(); die 'unexpected fallthrough'");
        @events = ();
        @predicates = ($kw eq 'while' ? 1 : 0);
        my $result = eval { scalar $run->() };
        my $error = $@;
        my $body_context = $exit eq 'return' ? 'scalar' : 'list';
        is_deeply(\@events, ['P:scalar', "B:$body_context"],
                  "$exit before $kw backedge");
        if ($exit eq 'return') {
            is($result, 'last', "return $kw value");
            is($error, '', "return $kw succeeds");
        } else {
            like($error, qr/^firstlast at /, "die $kw unwinds");
        }
    }
}

done_testing();
