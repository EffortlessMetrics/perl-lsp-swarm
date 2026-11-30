package Fixture::Shipment;
use strict;
use warnings;

sub price {
    my ($units) = @_;
    return $units * 7;
}

1;
