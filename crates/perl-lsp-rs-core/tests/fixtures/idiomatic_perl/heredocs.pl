use strict;
use warnings;

my $name = 'World';
print <<"TEXT", <<'RAW';
Hello $name, @{[ 1 + 1 ]} times
TEXT
Not $interpolated @here
RAW
print lc(<<~INDENTED);
    Dear $name,
      indented
    INDENTED
