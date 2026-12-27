use strict;
use warnings;

my @words = (' Foo ', 'bar');
for (@words) {
    s/^\s+|\s+$//g;
    tr/A-Z/a-z/;
    next unless /\w/;
    print;
    print "\n" if length;
}
my @upper = map { uc } @words;
my @long  = grep { length > 2 } @upper;
print scalar(@long), "\n";
