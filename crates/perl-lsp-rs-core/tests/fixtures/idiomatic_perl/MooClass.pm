package MooClass;

use Moo;

has name  => (is => 'ro', required => 1);
has items => (is => 'lazy', default => sub { [] });
has count => (is => 'rw', isa => sub { die "bad count\n" unless $_[0] =~ /^\d+$/ });

sub BUILD {
    my ($self, $args) = @_;
    $self->count(0) unless exists $args->{count};
    return;
}

around name => sub {
    my ($orig, $self, @rest) = @_;
    return uc $self->$orig(@rest);
};

sub add {
    my ($self, @new) = @_;
    push @{ $self->items }, @new;
    return $self;
}

1;
