my $matched = $text =~ m/foo(bar)?/i;
(my $copy = $orig) =~ s/old/new/g;
$str =~ tr/a-z/A-Z/;
my $compiled = qr/\d+\.\d+/x;
if ($input =~ /^(\w+)\s*=\s*(.+)$/) {
    my ($key, $value) = ($1, $2);
}
my $size = -s $file;
if (-s $fh) { say "nonempty"; }
my %h = (x => 1, y => 2);
$h{s} = 1;
my %r = (s => 1, tr => 2, y => 3);
s/cat/dog/;
$_ =~ s/^\s+|\s+$//g;
s{old}{new}g;
s{a{b}c}{d}g;
s#foo#bar#g;
s{a}{$h{x}}e;
s{a}{${v}};
s(a)(f(b))e;
my $x = s{
    pattern
}{
    replacement
}xe;
my $u = $text =~ s/x/y/gr;
my $q = $x / 2;
map {s/x/y/} @list;
foreach my $word (split /\s+/, $line) { $count{lc $word}++; }
my @fields = split(/\t/, $row);
my @names = grep { /^[a-z]+(\d)?$/i } @all;
print "blank\n" if /^\s*$/;
my %rule = (word => /\w+\y/, tag => 1);
my $half = $total / 2; my $third = $total / 3;
my $odd = $if / 2 + $h{split} / 3;
$total /= 2;
my $any = $x // $y;
print <<"USAGE"; my $after = 1;
Copy it with: cp a, /tmp
or look below (/usr
USAGE
my $still_code = "text";
