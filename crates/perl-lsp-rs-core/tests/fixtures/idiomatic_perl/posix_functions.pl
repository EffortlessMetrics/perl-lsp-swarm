use strict;
use warnings;

use POSIX qw(floor ceil strftime :sys_wait_h EINTR);

print floor(2.7), ceil(2.1), "\n";
print strftime('%Y-%m-%d', localtime), "\n";
my $kid = waitpid(-1, WNOHANG);
print "interrupted\n" if $kid < 0 && $! == EINTR;
