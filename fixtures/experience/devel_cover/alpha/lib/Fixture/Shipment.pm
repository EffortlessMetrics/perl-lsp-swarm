package Fixture::Shipment;
use strict;
use warnings;
use Fixture::Rates ();

sub price {
    my ($units) = @_;
    my $rate;
    if ($units > 0) {
        $rate = Fixture::Rates::regular();
    } else {
        $rate = 0;
    }
    return $units * $rate;
}

1;
