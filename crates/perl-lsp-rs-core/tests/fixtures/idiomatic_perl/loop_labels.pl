use strict;
use warnings;

my @grid = ([1, 2], [3, 4]);
ROW: for my $row (@grid) {
    for my $cell (@$row) {
        next ROW if $cell == 1;
        last ROW if $cell == 4;
        print "$cell\n";
    }
}
my $i = 0;
do { $i++ } while $i < 3;
print "$i\n" unless $i == 0;
