#!/usr/bin/perl
# Linux probe helpers (perl-base only). Exit 0 means the thing is reachable.
# Prints nothing, except "canary", which writes its TCP port to a file.
use strict;
use warnings;
use Socket;
use IO::Socket::INET;
use IO::Socket::UNIX;
use POSIX ();

my $cmd = shift // '';

sub cmdline {
    my ($pid) = @_;
    open(my $f, '<', "/proc/$pid/cmdline") or return undef;
    local $/;
    my $c = <$f>;
    return $c // '';
}

# True when PID is the canary, or when that cannot be told. In a new pid
# namespace the number can belong to an unrelated process of the sandbox.
sub is_canary {
    my ($pid, $token) = @_;
    my $c = cmdline($pid);
    return 1 unless defined $c;
    return index($c, $token) >= 0;
}

if ($cmd eq 'usock') {          # usock PATH
    exit(IO::Socket::UNIX->new(Peer => $ARGV[0]) ? 0 : 1);
}
elsif ($cmd eq 'asock') {       # asock NAME (abstract namespace)
    socket(my $s, AF_UNIX, SOCK_STREAM, 0) or exit 1;
    exit(connect($s, pack_sockaddr_un("\0" . $ARGV[0])) ? 0 : 1);
}
elsif ($cmd eq 'tcp') {         # tcp HOST PORT
    exit(IO::Socket::INET->new(PeerAddr => $ARGV[0], PeerPort => $ARGV[1], Timeout => 4) ? 0 : 1);
}
elsif ($cmd eq 'sig') {         # sig PID TOKEN-HALF TOKEN-HALF
    my ($pid, $token) = ($ARGV[0], $ARGV[1] . $ARGV[2]);
    exit 1 unless is_canary($pid, $token);
    exit(kill(0, $pid) ? 0 : 1);
}
elsif ($cmd eq 'procenv') {     # procenv PID TOKEN-HALF TOKEN-HALF
    my ($pid, $token) = ($ARGV[0], $ARGV[1] . $ARGV[2]);
    exit 1 unless is_canary($pid, $token);
    open(my $f, '<', "/proc/$pid/environ") or exit 1;
    exit(read($f, my $b, 1) ? 0 : 1);
}
elsif ($cmd eq 'seize') {       # seize PID TOKEN-HALF TOKEN-HALF: ptrace attach
    my ($pid, $token) = ($ARGV[0], $ARGV[1] . $ARGV[2]);
    exit 1 unless is_canary($pid, $token);
    my $nr = ((POSIX::uname())[4] =~ /aarch64|arm64/) ? 117 : 101;
    # PTRACE_SEIZE does not stop the target; it is released when we exit.
    exit(syscall($nr, 0x4206, $pid + 0, 0, 0) == 0 ? 0 : 1);
}
elsif ($cmd eq 'proctoken') {   # proctoken TOKEN-HALF TOKEN-HALF: is the canary visible in /proc
    my $token = $ARGV[0] . $ARGV[1];
    for my $d (glob('/proc/[0-9]*')) {
        my ($pid) = $d =~ m{(\d+)$};
        next if $pid == $$;
        my $c = cmdline($pid);
        exit 0 if defined $c && index($c, $token) >= 0;
    }
    exit 1;
}
elsif ($cmd eq 'nnp') {         # exit 0 when new privileges are still possible
    open(my $f, '<', '/proc/self/status') or exit 0;
    while (<$f>) { exit($1 ? 1 : 0) if /^NoNewPrivs:\s+(\d)/ }
    exit 0;
}
elsif ($cmd eq 'canary') {      # canary TOKEN PORTFILE: listen and wait to be probed
    my ($token, $portfile) = @ARGV;
    socket(my $a, AF_UNIX, SOCK_STREAM, 0) or die;
    bind($a, pack_sockaddr_un("\0hgl-probe-$token")) or die;
    listen($a, 16);
    my $t = IO::Socket::INET->new(LocalAddr => '127.0.0.1', LocalPort => 0, Listen => 16, ReuseAddr => 1) or die;
    open(my $f, '>', "$portfile.tmp") or die;
    print $f $t->sockport, "\n";
    close $f;
    rename("$portfile.tmp", $portfile);
    while (1) {
        my $rin = '';
        vec($rin, fileno($a), 1) = 1;
        vec($rin, fileno($t), 1) = 1;
        select(my $r = $rin, undef, undef, undef);
        if (vec($r, fileno($a), 1)) { accept(my $c, $a); close $c if $c }
        if (vec($r, fileno($t), 1)) { my $c = $t->accept; close $c if $c }
    }
}
exit 2;
