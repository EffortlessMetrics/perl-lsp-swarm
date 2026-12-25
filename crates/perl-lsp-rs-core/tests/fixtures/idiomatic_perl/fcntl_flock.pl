use strict;
use warnings;

use Fcntl qw(:flock SEEK_SET);

open my $fh, '+<', $0 or die $!;
flock($fh, LOCK_SH | LOCK_NB) or die "locked: $!";
seek $fh, 0, SEEK_SET;
flock $fh, LOCK_UN;
close $fh;
