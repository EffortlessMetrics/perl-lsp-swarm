use strict;
use warnings;

exit 0 if -t STDIN;
while (my $line = <STDIN>) {
    chomp $line;
    last if eof(STDIN);
    print "$.: $line\n";
}
close STDIN;
