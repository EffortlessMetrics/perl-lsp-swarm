use strict;
use warnings;

my $line = 'name = value';
if ($line =~ /^(\w+)\s*=\s*(?<value>\w+)$/) {
    print "$1 $2 $+{value} $-[1] $+[1] $&\n";
}
