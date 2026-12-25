use strict;
use warnings;

my $quiet = $0 eq 'quiet';
my %out   = (fh => \*STDOUT);
print { $quiet ? *STDERR : *STDOUT } "picked by a scalar\n";
print { @ARGV ? *STDERR : *STDOUT } "picked by an array\n";
print { $out{fh} } "from a hash\n";
