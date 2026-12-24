use strict;
use warnings;

my @parts = qw(a b c);
{
    local $, = '-';
    local $\ = "\n";
    print @parts;
}
{
    local $" = ':';
    print "@parts\n";
}
$| = 1;
local $; = '|';
