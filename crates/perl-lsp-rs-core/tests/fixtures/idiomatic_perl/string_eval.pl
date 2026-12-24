use strict;
use warnings;

my $value = eval '1 + 2';
die $@ if $@;
my $code = eval "sub { return \$_[0] * $value }" or die $@;
print $code->(4), "\n";
eval "require Data::Dumper; 1" or warn "no dumper: $@";
