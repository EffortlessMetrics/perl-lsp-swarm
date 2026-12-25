use strict;
use warnings;

use v5.36;
use feature 'state';

sub counter ($step = 1) {
    state $n = 0;
    return $n += $step;
}

say counter() for 1 .. 3;
say join ',', sort { $a <=> $b } (3, 1);
