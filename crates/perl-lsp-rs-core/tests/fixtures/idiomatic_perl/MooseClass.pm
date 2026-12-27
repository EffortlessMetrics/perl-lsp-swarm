package MooseClass;

use Moose;
use Try::Tiny;

has 'balance' => (is => 'rw', isa => 'Num', default => 0);
has 'log' => (
    traits  => ['Array'],
    is      => 'ro',
    isa     => 'ArrayRef[Str]',
    default => sub { [] },
    handles => { add_log => 'push' },
);

before 'balance' => sub { my $self = shift; $self->add_log('access') };

sub withdraw {
    my ($self, $amount) = @_;
    try {
        die "insufficient funds\n" if $amount > $self->balance;
        $self->balance($self->balance - $amount);
    }
    catch {
        $self->add_log("error: $_");
    };
    return $self->balance;
}

no Moose;
__PACKAGE__->meta->make_immutable;

1;
