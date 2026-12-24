use strict;
use warnings;

use Errno qw(ENOENT EACCES);

if (!open my $fh, '<', '/no/such/file') {
    print "missing\n" if $! == ENOENT || $! == EACCES;
    print "missing too\n" if $!{ENOENT};
}
