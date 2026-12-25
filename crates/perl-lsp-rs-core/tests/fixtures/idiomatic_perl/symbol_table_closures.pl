use strict;
use warnings;

for my $name (qw(red green)) {
    no strict 'refs';
    *{ __PACKAGE__ . "::$name" } = sub { return "<$name>@_</$name>" };
}
print main->can('red')->('text'), "\n";
