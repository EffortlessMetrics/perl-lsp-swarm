use strict;
use warnings;

my $first = $ARGV[0] // 'none';
my $count = @ARGV;
my $last  = $#ARGV;
while (my $arg = shift @ARGV) {
    print "$0: argument $arg\n";
}
print "$first $count $last\n";
