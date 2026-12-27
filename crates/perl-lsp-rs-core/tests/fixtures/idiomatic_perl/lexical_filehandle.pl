use strict;
use warnings;

open my $in, '<', $0 or die "Cannot open $0: $!";
while (my $line = <$in>) {
    next unless $line =~ /\S/;
    print "$.: $line";
}
close $in or die "Cannot close: $!";
