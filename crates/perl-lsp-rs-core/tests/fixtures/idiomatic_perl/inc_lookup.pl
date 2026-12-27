use strict;
use warnings;

my $where = $INC{'strict.pm'};
my $dir   = $INC[0];
unshift @INC, 'lib';
print "$where $dir\n" if exists $INC{'warnings.pm'};
