use strict;
use warnings;

use Config;

print "$Config{osname} $Config{archname}\n";
print "threads\n" if $Config{useithreads};
my $sep = $Config{path_sep};
print join($sep, 'a', 'b'), "\n";
