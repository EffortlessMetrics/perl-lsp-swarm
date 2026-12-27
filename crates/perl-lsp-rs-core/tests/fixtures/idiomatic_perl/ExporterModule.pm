package ExporterModule;

use strict;
use warnings;
use Exporter 'import';

our $VERSION     = '1.02';
our @EXPORT_OK   = qw(trim $Separator);
our %EXPORT_TAGS = (all => \@EXPORT_OK);
our $Separator   = ',';

sub trim {
    my $text = shift;
    $text =~ s/^\s+|\s+$//g;
    return $text;
}

1;
