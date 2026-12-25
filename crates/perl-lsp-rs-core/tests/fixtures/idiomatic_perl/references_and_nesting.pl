use strict;
use warnings;

my %config = (servers => [{ name => 'web', ports => [80, 443] }]);
push @{ $config{servers} }, { name => 'db', ports => [5432] };
for my $server (@{ $config{servers} }) {
    print "$server->{name}: @{ $server->{ports} }\n";
    print "first $$server{name} $server->{ports}[0]\n";
}
my %count;
$count{$_}++ for qw(a b a);
push @{ $count{list} }, 1;
print $config{servers}->@*, scalar(%count), "\n";
