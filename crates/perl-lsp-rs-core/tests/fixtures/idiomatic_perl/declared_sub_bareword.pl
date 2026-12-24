use strict;
use warnings;

sub limit { return 10 }

my $max = limit;
print "limit is $max\n";
print "over\n" if 11 > limit;
