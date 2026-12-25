use strict;
use warnings;

our $Verbose = 0;
our %Registry;
our @Stack = (1);

sub report { return $Verbose ? "loud\n" : "quiet\n" }

{
    local $Verbose = 1;
    local $Registry{temp} = 'x';
    local $Stack[0] = 2;
    print report();
}
print $main::Verbose, "\n";
