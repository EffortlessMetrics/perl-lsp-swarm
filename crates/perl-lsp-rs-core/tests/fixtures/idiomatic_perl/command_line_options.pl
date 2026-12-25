use strict;
use warnings;

use Getopt::Long qw(GetOptions);
use Data::Dumper;

local $Data::Dumper::Sortkeys = 1;
my %opt = (verbose => 0);
GetOptions(\%opt, 'verbose!', 'name=s', 'help' => sub { exit 0 })
    or die "usage: $0 [--verbose] [--name NAME]\n";
print Dumper(\%opt) if $opt{verbose};
