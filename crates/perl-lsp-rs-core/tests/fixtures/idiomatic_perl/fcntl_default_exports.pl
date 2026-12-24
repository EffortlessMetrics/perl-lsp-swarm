use strict;
use warnings;

use Fcntl;

sysopen(my $fh, $0, O_RDONLY) or die $!;
my $flags = fcntl($fh, F_GETFD, 0);
print $flags & FD_CLOEXEC ? "cloexec\n" : "inherit\n";
