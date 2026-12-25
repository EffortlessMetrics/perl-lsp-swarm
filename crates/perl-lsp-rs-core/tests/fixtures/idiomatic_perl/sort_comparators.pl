use strict;
use warnings;

my %age = (ann => 31, bob => 27);
my @by_age = sort { $age{$a} <=> $age{$b} or $a cmp $b } keys %age;
my @desc = reverse sort by_length @by_age;

sub by_length { length($a) <=> length($b) }

print "@desc\n";
