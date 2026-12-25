package ClassicObject;

use strict;
use warnings;
use Carp;
use parent -norequire, 'ClassicObject::Base';

our $AUTOLOAD;

sub new {
    my ($class, %args) = @_;
    my $self = bless { name => $args{name} || croak('name required') }, $class;
    return $self;
}

sub name {
    my $self = shift;
    $self->{name} = shift if @_;
    return $self->{name};
}

sub AUTOLOAD {
    my $self = shift;
    (my $method = $AUTOLOAD) =~ s/.*:://;
    return if $method eq 'DESTROY';
    croak "No method $method";
}

package ClassicObject::Base;

sub describe { return ref(shift) . "\n" }

1;

__END__

=head1 NAME

ClassicObject - documentation isn't parsed as code: $undeclared

=cut
