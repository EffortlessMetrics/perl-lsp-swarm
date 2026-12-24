use strict;
use warnings;

my @list = (1, 2, 3);
my %map  = (a => 1, b => 2, c => 3);
print $list[0], $list[-1], $list[$#list], "\n";
print @list[0, 1], @map{qw(a b)}, "\n";
my %pair = map { $_ => $map{$_} } grep { exists $map{$_} } qw(a c);
my %sub  = %map{'a', 'b'};
delete @map{qw(a b)};
print join(',', %pair, %sub, %map), "\n";
