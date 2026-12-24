use strict;
use warnings;

print STDERR "to stderr\n";
printf STDOUT "%s\n", 'to stdout';
print {*STDERR} "through a glob\n";
print { $ENV{QUIET} ? *STDERR : *STDOUT } "chosen handle\n";
binmode STDOUT, ':encoding(UTF-8)';
STDOUT->flush;
