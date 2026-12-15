#!/usr/bin/perl
# Hostfs MAP_SHARED mmap probe for `uml4t __bench-hostfs`.
#
# Runs inside the guest and talks to the host through mailbox files next to
# the data file (no flock):
#   host.ready : "ready <round> <seq>"
#   guest.done : "done <round> <seq> <status> <mismatches> <verify_ms> <p50_us> <p99_us> [baseline_mbps]"
# It verifies every 4 KiB page against the deterministic host pattern,
# measures per-page fault latency and then ping-pongs on page 0 / page 1.
# Exit codes: 0 = measured, 3 = mmap tier unavailable (inconclusive).
use strict;
use warnings;

my $pairs = shift @ARGV;
$pairs = 1000 unless defined $pairs && $pairs =~ /^\d+$/ && $pairs > 0;

my $dir           = "/mnt/host/bench";
my $data          = "$dir/data.bin";
my $PAGE          = 4096;
my $POLL          = 0.010;    # 10 ms
my $TIMEOUT       = 15;       # s, one mailbox / ping wait
my $FINAL_TIMEOUT = 120;      # s, host may still be running ping-pong
my $SEED          = 0x5eed1234;
my $M32           = 0xFFFFFFFF;

my $hires = eval { require Time::HiRes; 1 };
sub now { return $hires ? Time::HiRes::time() : time() }

# Same 32-bit LCG as the host. Every intermediate value stays below 2**53, so
# Perl's doubles are exact and `& 0xFFFFFFFF` matches Rust's u32 wrapping.
sub round_seed { my ($round) = @_; return ($SEED ^ ($round * 2654435761)) & $M32 }
sub page_state { my ($seed, $page) = @_; return ($seed ^ ($page * 2654435761)) & $M32 }

sub expected_page {
    my ($seed, $page) = @_;
    my $state = page_state($seed, $page);
    my $out   = '';
    for (1 .. $PAGE / 4) {
        $state = ($state * 1664525 + 1013904223) & $M32;
        $out .= pack("V", $state);
    }
    return $out;
}

sub read_mail {
    my ($path) = @_;
    open(my $fh, '<', $path) or return undef;
    local $/;
    my $s = <$fh>;
    close($fh);
    return defined $s ? $s : '';
}

sub write_mail {
    my ($path, $text) = @_;
    my $tmp = "$path.tmp.$$";
    open(my $fh, '>', $tmp) or die "cannot write $tmp: $!\n";
    print $fh $text;
    close($fh);
    rename($tmp, $path) or die "cannot rename $tmp: $!\n";
}

sub wait_ready {
    my ($round, $timeout) = @_;
    my $deadline = now() + $timeout;
    while (now() < $deadline) {
        my $s = read_mail("$dir/host.ready");
        if (defined $s) {
            my @f = split(' ', $s);
            if (@f >= 3 && $f[0] eq 'ready' && $f[1] eq $round) {
                return $f[2] + 0;
            }
        }
        select(undef, undef, undef, $POLL);
    }
    die "timeout waiting for host.ready round $round\n";
}

sub percentile {
    my ($sorted, $p) = @_;
    return 0 unless @$sorted;
    my $rank = ($p / 100) * (@$sorted - 1);
    my $lo   = int($rank);
    my $hi   = $lo + 1 < @$sorted ? $lo + 1 : $lo;
    my $frac = $rank - $lo;
    return $sorted->[$lo] * (1 - $frac) + $sorted->[$hi] * $frac;
}

# Guest read baseline (only needed when the mmap tier is unavailable).
sub dd_baseline {
    my $out = `dd if=$data of=/dev/null bs=1M 2>&1`;
    if ($out =~ /([0-9.]+)\s*([kKMG]B)\/s/) {
        my ($v, $u) = ($1, uc($2));
        $v *= 1e3 if $u eq 'KB';
        $v *= 1e6 if $u eq 'MB';
        $v *= 1e9 if $u eq 'GB';
        return sprintf("%.1f", $v);
    }
    return 0;
}

# Returns (buffer, address, tier, length). The buffer aliases the mapping, so
# substr() reads and writes go straight to the shared pages. MAP_SHARED with
# PROT_WRITE needs an O_RDWR fd; a read-only fd gets EACCES from mmap.
sub open_mapping {
    open(my $fh, '+<', $data) or die "cannot open $data: $!\n";
    binmode($fh);
    my $len = -s $data;
    die "$data is empty\n" unless defined $len && $len > 0;
    my ($buf, $addr, $tier);

    if (eval { require Sys::Mmap; 1 }) {
        my $mapped;
        my $ok = eval {
            &Sys::Mmap::mmap($mapped, $len, 1 | 2, 1, $fh, 0);    # PROT_READ|PROT_WRITE, MAP_SHARED
            1;
        };
        if ($ok && defined $mapped) {
            $buf  = $mapped;
            $tier = 'Sys::Mmap';
            $addr = eval { unpack("J", pack("P", $buf)) };
        }
    }
    if (!defined $tier) {
        my $a = syscall(222, 0, $len, 1 | 2, 1, fileno($fh), 0);    # mmap, MAP_SHARED
        if ($a != -1 && $a != 0) {
            $buf  = unpack("P$len", pack("J", $a));
            $addr = $a;
            $tier = 'syscall';
        }
    }
    close($fh);
    return ($buf, $addr, $tier, $len);
}

# aarch64: msync = 227, MS_SYNC = 4. Best effort: the ping-pong still measures
# visibility when the kernel rejects it.
sub msync_range {
    my ($addr, $off, $len) = @_;
    return unless defined $addr;
    syscall(227, $addr + $off, $len, 4);
}

sub u64_at {
    my ($bufref, $off) = @_;
    return unpack("Q<", substr($$bufref, $off, 8));
}

sub put_u64 {
    my ($bufref, $off, $v) = @_;
    substr($$bufref, $off, 8, pack("Q<", $v));
}

# Compare every page and time each first touch (page fault) separately.
sub verify_all {
    my ($bufref, $len, $seed) = @_;
    my $pages      = int($len / $PAGE);
    my $mismatches = 0;
    my @fault;
    for my $p (0 .. $pages - 1) {
        my $t0  = now();
        my $got = substr($$bufref, $p * $PAGE, $PAGE);
        my $t1  = now();
        push @fault, ($t1 - $t0) * 1e6;
        my $want = expected_page($seed, $p);
        $mismatches++ if $got ne $want;
    }
    my @sorted = sort { $a <=> $b } @fault;
    return ($mismatches, \@sorted);
}

# ---- verify round ----------------------------------------------------------
my $seq0 = wait_ready(0, $TIMEOUT);
my ($buf, $addr, $tier, $len) = open_mapping();

if (!defined $tier) {
    my $base = dd_baseline();
    write_mail("$dir/guest.done", "done 0 $seq0 nommap 0 0 0 0 $base\n");
    print STDERR "no mmap tier: Sys::Mmap missing and the raw mmap fallback failed\n";
    exit 3;
}

# The raw fallback only reads through the mapping if unpack("P") aliases it:
# verify a known page before trusting any mismatch from that tier.
if ($tier eq 'syscall') {
    my $want = expected_page(round_seed(0), 0);
    if (substr($buf, 0, $PAGE) ne $want) {
        my $base = dd_baseline();
        # The mapping succeeded but page 0 does not match: a data mismatch,
        # which the host treats as a failure, not as "no mmap tier".
        write_mail("$dir/guest.done", "done 0 $seq0 guard 1 0 0 0 $base\n");
        print STDERR "raw mmap fallback does not alias the shared file\n";
        exit 3;
    }
}

my $t_verify = now();
my ($mismatches, $fault) = verify_all(\$buf, $len, round_seed(0));
my $verify_ms = (now() - $t_verify) * 1000;
my $p50       = percentile($fault, 50);
my $p99       = percentile($fault, 99);
write_mail("$dir/guest.done",
    sprintf("done 0 %d ok %d %.3f %.3f %.3f\n", $seq0, $mismatches, $verify_ms, $p50, $p99));

# ---- ping-pong: host writes even seq to page 0, guest acks seq+1 on page 1 ---
my $expected = 2;
for (my $i = 0; $i < $pairs; $i++) {
    my $deadline = now() + $TIMEOUT;
    my $spin     = 0;
    while (1) {
        my $v = u64_at(\$buf, 0);
        last if $v == $expected;
        die "timeout waiting for ping $expected (saw $v)\n" if now() > $deadline;
        select(undef, undef, undef, 0.001) if ++$spin % 10000 == 0;
    }
    put_u64(\$buf, $PAGE, $expected + 1);
    msync_range($addr, $PAGE, 8);
    $expected += 2;
}

# ---- final verify round: the host rewrites the pattern first ----------------
# This is also the host->guest coherence check: the host wrote the new pattern
# after the mapping existed, so zero mismatches means the guest saw it.
my $seq1 = wait_ready(1, $FINAL_TIMEOUT);
my ($mismatches2) = verify_all(\$buf, $len, round_seed(1));

# Guest->host coherence: write a token to page 1 offset 8 (unused by the
# ping-pong u64 at offset 0), msync when the tier gave us an address, and
# report it. The host reads the mapping back and compares.
my $token = 0x600D00000000 | ($seq1 & 0xFFFF);
put_u64(\$buf, $PAGE + 8, $token);
msync_range($addr, $PAGE + 8, 8);
write_mail("$dir/guest.done", "done 1 $seq1 ok $mismatches2 0 0 0 $token\n");
exit 0;
