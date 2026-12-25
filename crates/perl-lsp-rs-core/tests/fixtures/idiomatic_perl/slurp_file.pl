use strict;
use warnings;

my $text = do {
    local $/;
    open my $fh, '<', $0 or die $!;
    <$fh>;
};
my $size = -s $0;
print length($text), " $size\n";
