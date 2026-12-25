use strict;
use warnings;

sub connect_to {
    my ($host, %args) = @_;
    my $port = $args{port} // 80;
    my $first = $_[0];
    return "$host:$port $first";
}

print connect_to('localhost', port => 8080), "\n";
