use strict;
use warnings;

my $stop = 0;
$SIG{INT}  = sub { $stop = 1 };
$SIG{TERM} = 'IGNORE';
local $SIG{__WARN__} = sub { print "warning: $_[0]" };
local $SIG{ALRM} = \&on_alarm;

sub on_alarm { die "timeout\n" }

warn "stopping\n" if $stop;
