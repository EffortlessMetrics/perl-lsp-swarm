use strict;
use warnings;

while (my $line = <DATA>) {
    chomp $line;
    next if $line =~ /^#/;
    my ($key, $value) = split /\s*=\s*/, $line, 2;
    print "$key is $value\n";
}

__DATA__
# this isn't code: $undeclared
color = blue
