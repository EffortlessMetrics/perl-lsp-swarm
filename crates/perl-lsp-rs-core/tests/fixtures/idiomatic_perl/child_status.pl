use strict;
use warnings;

my $out = `echo hello`;
my $exit = $? >> 8;
system('true') == 0 or die "system failed: $?";
chomp $out;
print "$out $exit\n";
