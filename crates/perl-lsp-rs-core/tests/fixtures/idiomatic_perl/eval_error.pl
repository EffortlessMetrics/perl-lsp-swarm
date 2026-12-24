use strict;
use warnings;

my $ok = eval { die { code => 42 }; 1 };
if (!$ok) {
    my $err = $@;
    print "code $err->{code}\n" if ref $err;
}
eval { die "plain\n" };
print "failed: $@" if $@;
