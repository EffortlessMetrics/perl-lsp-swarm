use strict;
use warnings;

use List::Util qw(first sum0 max reduce any);
use Scalar::Util qw(blessed looks_like_number);

my @nums = grep { looks_like_number($_) } qw(3 1 x 2);
my $big     = first { $_ > 2 } @nums;
my $product = reduce { $a * $b } @nums;
print "any\n" if any { $_ == 1 } @nums;
print sum0(@nums), max(@nums), $big, $product, "\n";
print "plain\n" unless blessed \@nums;
