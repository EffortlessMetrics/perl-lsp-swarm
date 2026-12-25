use strict;
use warnings;

my $home = $ENV{HOME} // '/tmp';
local $ENV{LC_ALL} = 'C';
$ENV{PATH} = "$home/bin:$ENV{PATH}" if exists $ENV{PATH};
my @names = sort keys %ENV;
print "$home has ", scalar(@names), " variables\n";
