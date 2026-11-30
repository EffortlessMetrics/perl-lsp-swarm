use strict;
use warnings;
use FindBin;
use lib "$FindBin::Bin/../lib";
use Fixture::Shipment ();
use Test::More tests => 1;

subtest 'alpha shipment price' => sub {
    is(Fixture::Shipment::price(2), 6, 'two units at the alpha rate');
};
