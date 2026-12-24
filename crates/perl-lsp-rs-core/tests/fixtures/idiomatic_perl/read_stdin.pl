use strict;
use warnings;

exit 0 if -t STDIN;
while (my $line = <STDIN>) {
    chomp $line;
    print "$.: $line\n";
    last if eof(STDIN);
}
close STDIN;
