// b8f3f7979d6bbc50, compute: CS_WriteRasterClassificationResults_71bbdf9d_Wrapped. Sorts the screen's 16 x 16
// tiles into the lists of their classes: one thread a tile, 1024 a group (16 console waves of 64).
//
// Console-program provenance (addresses are the console program's listing, with the translation as reference):
//
// The tile: gid = (s6 << 10) + v0 (0x24; s6 the group, plus the first group of this part, Other(260)); its
// x = gid % s10 and y = gid / s10 (0x50-0xc4, the console's division by the reciprocal; s8, s9, s10 = dwords
// 0-2 of table 1 +0x60's constants, 0x2c-0x44). A thread with 16 x < f17 and 16 y < f18 (floats at bytes 68,
// 72 of table 1 +0x0, 0xa4, 0xdc-0xf4) and gid < s9 (0x10c) reads its word, element 2 s9 + gid of table 0
// +0x780's typed buffer (0x114, 0x124), and is live: the others leave EXEC for good (0x12c, 0x130), and a
// console wave with no live lane ends (0x134).
//
// Its classes (0x138-0x280), none unless bit 0 of the word is set: with A = !bit9 && (bit4 || bit 8 of s8),
//   bit1 == 0: bit11 ? (bit10 ? 15 : A ? 12 : 10) : (bit10 ? 6 : A ? 3 : 1)
//   bit1 == 1: bit11 ? (A ? (bit10 ? 14 : 11) : (bit10 ? 13 : 9)) : (A ? (bit10 ? 5 : 2) : (bit10 ? 4 : 0))
// and a second one, 18 + bit6 + (bit13 ? 2 : 0), when bit2 or bit13 is set; a mask of 25 bits (classes 0-24).
// Note: each live thread produces at most 2 disjoint classes: c0 in {0..6, 9..15} (14 classes) and optional
// c1 in {18..21} (4 classes); classes {7, 8, 16, 17, 22, 23, 24} are statically unreachable.
//
// The lists (0x28c-0x110c): on the console, thread 0, if live, clears group-shared dwords 0-799 (0x28c-0xf2c);
// a barrier (0xf34); per class c the console wave's count of its live lanes in c goes to dword c * 32 + w
// (w = v0 >> 6; the first live lane writes it, 0xf80-0xf9c) and each lane keeps the count of those below it
// (mbcnt, 0xf6c, 0xf7c); a barrier (0xfbc); thread 0, if live, makes the counts of each class exclusive sums
// over the 16 waves (0xfe8-0x1024) and puts the group's first element of class c, the dword at element s6,
// byte 4 c of table 1 +0x40, into dword 800 + c (0x1028-0x1048); a barrier (0x105c); then each live thread,
// per class c of its mask, stores (y << 8) | x | (word << 16) as one packed word in table 0 +0x780's
// typed buffer at element (dword c of table 1 +0x20) + dword 800 + c + dword c * 32 + w + its count below
// (0x1060-0x110c). The program writes memory there alone.
//
// The interface is the translation's: user data b0 space0, 8 dwords (4: table 0, root parameter 0; 5: table 1,
// root parameter 1; 6: Other(260)); t252, t253 space1. Table 0 +0x780 is the R32_UINT tile list,
// read and written as one uint per element. Table 1 +0x0 is a raw SRV; +0x20 and +0x40 are raw
// UAVs, read only, their strides 8 and 100 the translation's, from the container's resource entries; +0x60 a
// constant view read as raw bytes (README "Descriptors"). [numthreads(1024, 1, 1)], wave-size parameterized via
// WaveGetLaneCount() (no [WaveSize(32)] attribute).
//
// What the translation had and this file does not (inherited from `main`'s listing breakdown):
// - its meetings: the barriers around each of thread 0's clears (0x2ac-0xf24) and each pass of its sums
//   (0xfe8-0x1024), and the exchanges of the two host waves of a console wave in each pass of the counts
//   (0xf3c-0xfb4). Here, `xch[18][33]` fuses the counts and prefix sums across 3 group-shared barriers.
// - its whole-group tests (WaveActiveAnyTrue and the exchange of the host waves' flags) for the console's
//   skips: each lane's own branch. 0xfc (the load) and 0x1090 (a class's store): no operation across lanes
//   between the branch and its target. 0x28c and 0xfc4: thread 0 alone ran the code they skip on the console.
//   0x134 (a console wave with no live lane ends; in the translation both its host waves return): here its
//   threads go on to the barriers but are not live, and every operation after 0x134 that crosses lanes
//   masks with `live` (via sentinel `k0/k1 = 255u`), so non-live threads add nothing, as lanes out of EXEC
//   add nothing on the console.
// - the first-lane read of the reciprocal (0x68; made from s10 alone at 0x44-0x64) and first-lane /
//   first-live-lane reads in the sums (0x1014): each lane computes from s10, and prefix sums run per class.
// - the guard of 4,096 passes on each loop. The loops' own stops: the counts at 25 classes (0xfb0
//   s_cmp_eq_u32 s5, 25), the sums at 16 waves (0xffc s_cmp_gt_u32 s10, 15) and 25 classes (0x1034), the
//   stores at 25 classes (0x1108); only the 18 reachable classes need rows.
// - each slot read from its list at every use: read once, where the console loads the descriptor (table 1
//   +0x60 0x2c, table 0 +0x780 0x38, table 1 +0x0 0x80, table 1 +0x40 0xfc8, table 1 +0x20 0x1060), and the
//   shifts with them; table 0 +0x780 is one handle for the load (0x124) and the stores (0x10f4), as the
//   console's one descriptor s[12:15].
// - thread 0's clears and sums: narrow waves share 32 buckets, cleared by the first 576 group
//   indices. Larger waves overwrite their own counts. All paths skip base reads for empty rows.
// - the barriers' order of all memory (AllMemoryBarrierWithGroupSync): each orders group-shared memory alone.
//   Every buffer read before a barrier has its value used before it, and every buffer write follows the last
//   barrier.
// - bounds: the read of a table's list, none; the shift's index into t253, min MAX_BIAS_IDX (2097151) alone;
//   table 1 +0x0's offsets, none: the console's are the literal 0x44 and 0x48 (0xa4); table 1 +0x20's, none:
//   8 c with c up to 24 (0x1108) and the shift at most 12.
// Bounds kept: a slot from a list, min NULL_SLOT (via view_heap_layout.hlsli for 1M and 2M builds); the
// constant view's offset, min MAX_BYTE (2147483584); table 1 +0x40's offset, 100 * group + 4 * c (group not
// bounded in the listing), the wrap test and min MAX_BYTE; the typed buffer's elements, 2 * count + gid and
// the scatter index at 0x10ec (count and the dwords of table 1 +0x20 and +0x40 not bounded in the listing),
// min MAX_ELEMENT (134217727).
// - the legacy multiply's test for a zero operand in the division (0x5c): replaced together with the
//   reciprocal division (0x50-0xc4) by guarded 32-bit unsigned division below.
//
// Changes from the fixed-wave replacement:
//   1. Parameterizes wave math via `WaveGetLaneCount()` instead of `[WaveSize(32)]`:
//      - Only non-Turing discrete NVIDIA Wave32 hosts select this variant automatically.
//        Other hosts keep the original replacement unless testing with LARP_B8F3F797_REPLACE=1.
//   2. Replaces `uint64_t` reciprocal division (0x50-0xc4, which required optional `Int64ShaderOps`)
//      with exact 32-bit unsigned division guarded by `width != 0u`.
//   3. Counts 18 classes with seven ballots and scans at most 32 columns per class.
//      Three group barriers suffice, including initialization of the wave counter.
//   4. Narrow waves count ordered quartets, not the arrival order of their class atomics.
//
// Not established (load-bearing assumptions & intentional divergences):
// - As in the translation, the counter assigns whole slices to waves. Physical arrival order
//   can change which wave handles which slice, not which gid writes each rank. The group must
//   consist of full waves of one power-of-two width (4..128); no gidx-to-lane mapping is used.
// - Thread 0 / `live0 == false`: the console cleared and summed only when thread 0 was live (0x28c, 0xfc4);
//   when thread 0 was not live while a later thread was (possible only if thread 0 failed the x edge test while
//   a later row wrapped to x = 0), the console left dwords 0-824 uninitialized/raw. This replacement instead
//   scans and loads the bases only for non-empty classes, so live threads in any class still
//   get well-defined prefix sums and base offsets (and empty classes skip global `bv`/`fv` loads).
// - `width == 0` divergence from the fixed-wave replacement: the console's `v_rcp_iflag_f32` (0x58)
//   + corrections (0x98-0xc4) produced exact quotient/remainder for `s10 != 0`; for `s10 == 0`, the previous
//   `main` host replacement (and the translation) evaluated `1.0 / 0.0` and passed `+inf` through host `uint`
//   conversion (implementation-defined on the host, rather than an established console behavior). Here, the
//   32-bit integer division path explicitly forces `live = false` when `width == 0u` to avoid divide-by-zero
//   UB; for all valid screen resolutions (`width = ceil(screen_w / 16) > 0`), the 32-bit unsigned division is
//   bit-exact with the console's quotient and remainder.
// - The strides of table 1 +0x40 and +0x20 (100, 8) are the translation's, not read in the listing (they are
//   the console descriptors').
// - The bounds kept above, for want of a bound in the listing.

#include "view_heap_layout.hlsli"

cbuffer UserData : register(b0, space0)
{
    uint4 ud[2]; // ud[1].x = table 0 (dw4), ud[1].y = table 1 (dw5), ud[1].z = Other(260)
};

ByteAddressBuffer table_lists : register(t252, space1);
ByteAddressBuffer view_shifts : register(t253, space1);

static const uint MAX_BYTE     = 2147483584u;
static const uint MAX_ELEMENT  = 134217727u;
static const uint MAX_BIAS_IDX = 2097151u;

// 2,380 bytes including the counter. Stride 33 gives adjacent rows distinct
// banks on 32-bank LDS. Non-Wave32 scans use column 32 for the class base.
groupshared uint wave_ctr;
groupshared uint xch[18][33];

// One mask word at a time: .x for Wave32, .xy for Wave64 and all
// four for Wave128. A shift by 32 would not be portable.
uint prior_bits(uint lane, uint start)
{
    uint bits = (1u << (lane & 31u)) - 1u;
    return lane < start ? 0u : (lane >= start + 32u ? ~0u : bits);
}

uint match_bit(uint bits, uint key, uint bit)
{
    return (key & bit) != 0u ? bits : ~bits;
}

uint primary(uint key, uint a, uint b, uint c, uint d)
{
    return match_bit(a, key, 1u) & match_bit(b, key, 2u)
         & match_bit(c, key, 4u) & match_bit(d, key, 8u);
}

uint secondary(uint key, uint active, uint a, uint b)
{
    return active & match_bit(a, key, 1u) & match_bit(b, key, 2u);
}

// Eight 3-bit counts per bucket, each at most four. Count each bit plane
// separately so addition cannot carry from one quartet into its neighbour.
uint quartet_sum(uint counts)
{
    return countbits(counts & 0x249249u)
        + 2u * countbits(counts & 0x492492u)
        + 4u * countbits(counts & 0x924924u);
}

uint destination(uint ki, uint bucket, uint t, uint below, uint wsize)
{
    uint entry = xch[ki][bucket];
    if (wsize == 32u)
        return entry + below;
    if (wsize > 32u)
        return xch[ki][32] + entry + below;

    uint prior = (1u << (3u * ((t >> 2u) & 7u))) - 1u;
    return xch[ki][32] + (entry >> 21u) + quartet_sum(entry & prior) + below;
}

uint list_word(uint table, uint b)
{
    return table_lists.Load(((table + b) >> 5u) << 2u);
}

uint view_shift(uint e)
{
    return view_shifts.Load(min(e, MAX_BIAS_IDX) << 2u);
}

// The console stores the first output index in two parts. Empty classes need neither.
uint class_base(uint table1, uint group, uint ki)
{
    uint c = (ki < 7u) ? ki : ((ki < 14u) ? (ki + 2u) : (ki + 4u));

    uint be = list_word(table1, 64u);
    uint bs = view_shift(be);
    RWByteAddressBuffer bv = ResourceDescriptorHeap[min(be, NULL_SLOT)];
    uint off   = group * 100u + (c << 2u);
    uint off_s = off + bs;
    uint group_base = bv.Load(min(off_s < bs ? off : off_s, MAX_BYTE));

    uint fe = list_word(table1, 32u);
    uint fs = view_shift(fe);
    RWByteAddressBuffer fv = ResourceDescriptorHeap[min(fe, NULL_SLOT)];
    uint first_c = fv.Load((c << 3u) + fs);
    return first_c + group_base;
}

[numthreads(1024, 1, 1)]
void main(uint3 group_id : SV_GroupID, uint gidx : SV_GroupIndex)
{
    uint4 u = ud[1u];
    uint table0 = u.x;
    uint table1 = u.y;
    uint group  = group_id.x + u.z;

    uint wsize = WaveGetLaneCount();
    bool narrow = wsize < 32u;
    if (narrow && gidx < 576u)
        xch[gidx >> 5u][gidx & 31u] = 0u;
    if (gidx == 0u)
        wave_ctr = 0u;
    GroupMemoryBarrierWithGroupSync(); // Barrier #1

    uint lane = WaveGetLaneIndex();
    uint wave_idx = 0u;
    if (WaveIsFirstLane())
        InterlockedAdd(wave_ctr, 1u, wave_idx);
    uint host_wave = WaveReadLaneFirst(wave_idx);
    uint t = host_wave * wsize + lane;
    uint bucket = narrow ? (t >> 5u) : host_wave;
    uint gid       = (group << 10u) + t;

    // Table 1 +0x60 (CBV): k.x = flags, k.y = count, k.z = width
    uint ce = list_word(table1, 96u);
    bool ce_heap = (ce >> 31u) != 0u;
    ByteAddressBuffer cv = ResourceDescriptorHeap[ce_heap ? HEAP_VIEW_SLOT : min(ce, NULL_SLOT)];
    uint4 k = cv.Load4(min(ce_heap ? (ce << 4u) : 0u, MAX_BYTE));
    uint count = k.y;
    uint width = k.z;

    RWBuffer<uint> words = ResourceDescriptorHeap[min(list_word(table0, 1920u), NULL_SLOT)];

    // Exact 32-bit tile coordinates (avoids uint64_t / Int64ShaderOps requirement).
    uint x = 0u, y = 0u;
    if (width != 0u)
    {
        y = gid / width;
        x = gid - y * width;
    }

    // Table 1 +0x0: screen tile edge bounds (+68, +72)
    uint se = list_word(table1, 0u);
    uint ss = view_shift(se);
    ByteAddressBuffer sv = ResourceDescriptorHeap[min(se, NULL_SLOT)];
    float2 edge = asfloat(sv.Load2(68u + ss));

    // Intentional divergence from the fixed-wave replacement for width == 0 (see header "Not established"):
    // forcing `live = false` avoids divide-by-zero / implementation-defined `+inf`->`uint` conversion.
    bool live = (width != 0u) && (edge.x > float(x << 4u)) && (edge.y > float(y << 4u)) && (gid < count);
    uint word = 0u;
    if (live)
        word = words[min((count << 1u) + gid, MAX_ELEMENT)];

    // Classify into compact indices k0 in 0..13 (classes 0..6, 9..15) and optional k1 in 14..17 (18..21).
    // All threads reach the ballots, including those without a class.
    bool has_c0 = live && ((word & 1u) != 0u);
    uint k0 = 255u;
    uint k1 = 255u;
    if (has_c0)
    {
        // The eight nibbles encode the table above for bit11 = 0,
        // indexed by (bit10, A, bit1). Bit11 selects the next seven rows.
        uint a = ((word & 0x200u) == 0u && ((word & 16u) | ((k.x >> 8u) & 1u)) != 0u) ? 1u : 0u;
        uint idx = ((word >> 8u) & 4u) | (a << 1u) | ((word >> 1u) & 1u);
        k0 = ((0x56462301u >> (idx * 4u)) & 15u) + 7u * ((word >> 11u) & 1u);
        if ((word & 0x2004u) != 0u)
            k1 = 14u + ((word >> 6u) & 1u) + ((word >> 12u) & 2u);
    }

    // Use nonzero primary codes 1..14. Every match includes at least one
    // positive ballot, so complemented bits never count inactive lanes.
    // Secondary codes use a separate presence ballot for the same reason.
    uint code = has_c0 ? k0 + 1u : 0u;
    uint4 m0 = WaveActiveBallot((code & 1u) != 0u);
    uint4 m1 = WaveActiveBallot((code & 2u) != 0u);
    uint4 m2 = WaveActiveBallot((code & 4u) != 0u);
    uint4 m3 = WaveActiveBallot((code & 8u) != 0u);
    uint4 active1 = WaveActiveBallot(k1 != 255u);
    uint4 n0 = WaveActiveBallot((k1 & 1u) != 0u);
    uint4 n1 = WaveActiveBallot((k1 & 2u) != 0u);

    uint prior = prior_bits(lane, 0u);
    if (narrow)
        prior &= 15u << (lane & ~3u);
    uint below0 = countbits(primary(code, m0.x, m1.x, m2.x, m3.x) & prior);
    uint below1 = countbits(secondary(k1, active1.x, n0.x, n1.x) & prior);
    if (narrow)
    {
        // Atomic return order need not agree with wave_ctr. Use disjoint
        // fields for successive quartets; rank inside a quartet is above.
        uint unit = 1u << (3u * ((t >> 2u) & 7u));
        if (has_c0) InterlockedAdd(xch[k0][bucket], unit);
        if (k1 != 255u) InterlockedAdd(xch[k1][bucket], unit);
    }
    else
    {
        uint key = lane + 1u;
        uint cnt = 0u;
        if (lane < 14u)
            cnt = countbits(primary(key, m0.x, m1.x, m2.x, m3.x));
        else if (lane < 18u)
            cnt = countbits(secondary(lane, active1.x, n0.x, n1.x));

        [branch]
        if (wsize > 32u)
        {
            uint ymask = prior_bits(lane, 32u);
            below0 += countbits(primary(code, m0.y, m1.y, m2.y, m3.y) & ymask);
            below1 += countbits(secondary(k1, active1.y, n0.y, n1.y) & ymask);
            if (lane < 14u)
                cnt += countbits(primary(key, m0.y, m1.y, m2.y, m3.y));
            else if (lane < 18u)
                cnt += countbits(secondary(lane, active1.y, n0.y, n1.y));
        }
        [branch]
        if (wsize == 128u)
        {
            uint zmask = prior_bits(lane, 64u);
            uint wmask = prior_bits(lane, 96u);
            below0 += countbits(primary(code, m0.z, m1.z, m2.z, m3.z) & zmask)
                    + countbits(primary(code, m0.w, m1.w, m2.w, m3.w) & wmask);
            below1 += countbits(secondary(k1, active1.z, n0.z, n1.z) & zmask)
                    + countbits(secondary(k1, active1.w, n0.w, n1.w) & wmask);
            if (lane < 14u)
                cnt += countbits(primary(key, m0.z, m1.z, m2.z, m3.z))
                     + countbits(primary(key, m0.w, m1.w, m2.w, m3.w));
            else if (lane < 18u)
                cnt += countbits(secondary(lane, active1.z, n0.z, n1.z))
                     + countbits(secondary(lane, active1.w, n0.w, n1.w));
        }
        if (lane < 18u)
            xch[lane][host_wave] = cnt;
    }

    GroupMemoryBarrierWithGroupSync(); // Barrier #2

    if (wsize == 32u)
    {
        if (host_wave < 18u)
        {
            uint n = xch[host_wave][lane];
            if (WaveActiveAnyTrue(n != 0u))
            {
                uint prefix = WavePrefixSum(n);
                xch[host_wave][lane] = class_base(table1, group, host_wave) + prefix;
            }
        }
    }
    else if (t < 18u)
    {
        // Wave64/128 have fewer waves than rows. One thread scans a row.
        uint columns = narrow ? 32u : 1024u / wsize;
        uint sum = 0u;
        [loop]
        for (uint i = 0u; i < columns; ++i)
        {
            uint counts = xch[t][i];
            // Prefix <= 992. Only the first seven counts can precede a quartet.
            xch[t][i] = narrow ? (sum << 21u) | (counts & 0x1fffffu) : sum;
            sum += narrow ? quartet_sum(counts) : counts;
        }
        if (sum != 0u)
            xch[t][32] = class_base(table1, group, t);
    }

    GroupMemoryBarrierWithGroupSync(); // Barrier #3

    if (has_c0)
    {
        uint value = (y << 8u) | x | (word << 16u);
        words[min(destination(k0, bucket, t, below0, wsize), MAX_ELEMENT)] = value;
        if (k1 != 255u)
            words[min(destination(k1, bucket, t, below1, wsize), MAX_ELEMENT)] = value;
    }
}
