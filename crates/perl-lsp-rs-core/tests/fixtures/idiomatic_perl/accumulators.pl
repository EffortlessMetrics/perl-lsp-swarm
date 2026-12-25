use strict;
use warnings;

my (@out, %seen, $total);
for my $item (qw(b a b)) {
    next if $seen{$item}++;
    push @out, $item;
    $total += length $item;
}
print "@out $total\n";
