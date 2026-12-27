use strict;
use warnings;

open(SOURCE, '<', $0) or die "Cannot open $0: $!";
my $first = <SOURCE>;
my @rest  = <SOURCE>;
close(SOURCE);
print $first, scalar(@rest), "\n";
