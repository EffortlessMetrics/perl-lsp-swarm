use strict;
use warnings;

use File::Spec;
use File::Basename;
use Cwd qw(getcwd);

my $path = File::Spec->catfile(getcwd, basename($0));
if (-e $path && -r _) {
    my ($size, $mtime) = (stat $path)[7, 9];
    print "$size $mtime\n";
}
print dirname($path), "\n";
