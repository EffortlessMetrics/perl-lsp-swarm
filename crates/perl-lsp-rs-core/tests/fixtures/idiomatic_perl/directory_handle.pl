use strict;
use warnings;

opendir my $dh, '.' or die "Cannot open directory: $!";
my @files = grep { !/^\./ && -f } readdir $dh;
closedir $dh;
opendir(DIR, '.') or die $!;
my @all = readdir(DIR);
closedir(DIR);
print scalar(@files), ' of ', scalar(@all), "\n";
