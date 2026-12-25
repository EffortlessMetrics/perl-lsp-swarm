use strict;
use warnings;

print "pid $$ as $< running $0 on $^O under $^X since $^T\n";
printf "perl %vd\n", $^V;
my $uid = $>;
my ($gid) = split ' ', $(;
print "$uid $gid $]\n";
