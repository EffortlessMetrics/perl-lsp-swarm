use strict;
use warnings;

my $word = qr/(?<word>\w+)/x;
my $text = 'one two  three';
my $n = () = $text =~ /$word/g;
(my $copy = $text) =~ s{\s+}{ }g;
my $slug = $text =~ s/$word/ucfirst $+{word}/ger;
while ($text =~ /\G\s*(\w+)/gc) { print pos($text), $1, "\n" }
print "$n $copy $slug\n";
