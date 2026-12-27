use strict;
use warnings;

use constant PI => 3.14159;
use constant { DEBUG => 0, LEVELS => [qw(low high)] };
use constant COLORS => qw(red green);

print PI * 2, "\n";
print "debug\n" if DEBUG;
print LEVELS->[1], (COLORS)[0], "\n";
print __PACKAGE__->can('PI') ? "ok\n" : "no\n";
