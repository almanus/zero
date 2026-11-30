// Zero video shaders (compiled at runtime with newLibraryWithSource).
//
// One pass: YCbCr -> RGB (BT.709, limited or full range), aspect-correct placement is done
// with the viewport (letterbox = render-pass clear), scaling filter chosen per mode:
//   0 Linear  : bilinear
//   1 Integer : nearest at an integer scale (the viewport is an exact multiple)
//   2 Sharp   : "sharp bilinear" (nearest inside texels, bilinear only across texel edges)
//   3 Nearest : nearest neighbour
// Optional cheap sharpen (luma, 4-tap cross), off by default.
#include <metal_stdlib>
using namespace metal;

struct VOut {
    float4 pos [[position]];
    float2 uv;
};

struct Params {
    float2 src_size;    // luma size in pixels
    float2 dst_size;    // viewport size in pixels
    float  sharp_scale; // dst / src (>= 1), used by Sharp
    float  sharpen;     // 0 = off
    uint   mode;        // see header
    uint   flags;       // bit0: full range, bit1: '2vuy' byte order (RG8 fallback only)
};

struct Overlay {
    float2 size;        // overlay design size (unused by the math, kept for alignment)
    uint   ms;          // milliseconds to display
    uint   frame;       // presented frame counter
};

constexpr sampler s_linear(filter::linear, address::clamp_to_edge, coord::normalized);
constexpr sampler s_nearest(filter::nearest, address::clamp_to_edge, coord::normalized);

// Fullscreen triangle covering the current viewport; uv (0,0) = top-left.
vertex VOut vs_main(uint vid [[vertex_id]]) {
    float2 p = float2(float((vid << 1) & 2), float(vid & 2));
    VOut o;
    o.pos = float4(p * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
    o.uv = p;
    return o;
}

static float2 sharp_uv(float2 uv, float2 src, float scale) {
    float2 texel = uv * src;
    float2 tf = floor(texel);
    float2 s = fract(texel);
    float region = 0.5 - 0.5 / max(scale, 1.0);
    float2 cd = s - 0.5;
    float2 f = (cd - clamp(cd, -region, region)) * max(scale, 1.0) + 0.5;
    return (tf + f) / src;
}

static float2 map_uv(float2 uv, constant Params& p) {
    return p.mode == 2u ? sharp_uv(uv, p.src_size, p.sharp_scale) : uv;
}

static bool use_nearest(constant Params& p) {
    return p.mode == 1u || p.mode == 3u;
}

static float3 ycc_to_rgb(float y, float cb, float cr, uint flags) {
    if ((flags & 1u) != 0u) {
        cb -= 0.5019608;
        cr -= 0.5019608;
    } else {
        y = (y - 0.0627451) * 1.1643836;   // (Y - 16) * 255/219
        cb = (cb - 0.5019608) * 1.1383929; // (C - 128) * 255/224
        cr = (cr - 0.5019608) * 1.1383929;
    }
    float3 rgb = float3(y + 1.5748 * cr,
                        y - 0.1873243 * cb - 0.4681243 * cr,
                        y + 1.8556 * cb);
    return saturate(rgb);
}

// Packed 4:2:2 through the hardware GBGR422 ('yuvs') / BGRG422 ('2vuy') formats:
// sampling returns R = Cr, G = Y, B = Cb with chroma reconstructed by the texture unit.
fragment float4 fs_packed(VOut in [[stage_in]],
                          texture2d<float> tex [[texture(0)]],
                          constant Params& p [[buffer(0)]]) {
    float2 uv = map_uv(in.uv, p);
    float4 c = use_nearest(p) ? tex.sample(s_nearest, uv) : tex.sample(s_linear, uv);
    float y = c.g;
    if (p.sharpen > 0.0) {
        float2 d = 1.0 / p.src_size;
        float n = tex.sample(s_linear, uv + float2(0.0, -d.y)).g;
        float s = tex.sample(s_linear, uv + float2(0.0, d.y)).g;
        float e = tex.sample(s_linear, uv + float2(d.x, 0.0)).g;
        float w = tex.sample(s_linear, uv + float2(-d.x, 0.0)).g;
        y = y + p.sharpen * (4.0 * y - (n + s + e + w)) * 0.5;
    }
    return float4(ycc_to_rgb(y, c.b, c.r, p.flags), 1.0);
}

// NV12 ('420v' / '420f'): R8 luma plane + RG8 chroma plane (Cb, Cr).
fragment float4 fs_biplanar(VOut in [[stage_in]],
                            texture2d<float> ty [[texture(0)]],
                            texture2d<float> tc [[texture(1)]],
                            constant Params& p [[buffer(0)]]) {
    float2 uv = map_uv(in.uv, p);
    bool nn = use_nearest(p);
    float y = nn ? ty.sample(s_nearest, uv).r : ty.sample(s_linear, uv).r;
    float2 c = tc.sample(s_linear, uv).rg;
    if (p.sharpen > 0.0) {
        float2 d = 1.0 / p.src_size;
        float n = ty.sample(s_linear, uv + float2(0.0, -d.y)).r;
        float s = ty.sample(s_linear, uv + float2(0.0, d.y)).r;
        float e = ty.sample(s_linear, uv + float2(d.x, 0.0)).r;
        float w = ty.sample(s_linear, uv + float2(-d.x, 0.0)).r;
        y = y + p.sharpen * (4.0 * y - (n + s + e + w)) * 0.5;
    }
    return float4(ycc_to_rgb(y, c.x, c.y, p.flags), 1.0);
}

// BGRA (sampled as RGBA by Metal).
fragment float4 fs_rgb(VOut in [[stage_in]],
                       texture2d<float> tex [[texture(0)]],
                       constant Params& p [[buffer(0)]]) {
    float2 uv = map_uv(in.uv, p);
    float4 c = use_nearest(p) ? tex.sample(s_nearest, uv) : tex.sample(s_linear, uv);
    if (p.sharpen > 0.0) {
        float2 d = 1.0 / p.src_size;
        float4 n = tex.sample(s_linear, uv + float2(0.0, -d.y));
        float4 s = tex.sample(s_linear, uv + float2(0.0, d.y));
        float4 e = tex.sample(s_linear, uv + float2(d.x, 0.0));
        float4 w = tex.sample(s_linear, uv + float2(-d.x, 0.0));
        c = c + p.sharpen * (4.0 * c - (n + s + e + w)) * 0.5;
    }
    return float4(saturate(c.rgb), 1.0);
}

// Fallback for GPUs/drivers that refuse the 4:2:2 texture formats: the packed buffer is
// viewed as RG8 (one texel per pixel: (Y, C) for 'yuvs', (C, Y) for '2vuy') and chroma is
// reconstructed by hand. Bilinear is done manually on YCbCr.
static float3 fetch_ycc(texture2d<float> tex, int2 q, uint flags) {
    int w = int(tex.get_width());
    int h = int(tex.get_height());
    q = clamp(q, int2(0, 0), int2(w - 1, h - 1));
    int base = q.x & ~1;
    float2 t0 = tex.read(uint2(uint(base), uint(q.y))).rg;
    float2 t1 = tex.read(uint2(uint(min(base + 1, w - 1)), uint(q.y))).rg;
    float2 tq = tex.read(uint2(q)).rg;
    bool uyvy = (flags & 2u) != 0u;
    float y = uyvy ? tq.y : tq.x;
    float cb = uyvy ? t0.x : t0.y;
    float cr = uyvy ? t1.x : t1.y;
    return float3(y, cb, cr);
}

fragment float4 fs_packed_rg(VOut in [[stage_in]],
                             texture2d<float> tex [[texture(0)]],
                             constant Params& p [[buffer(0)]]) {
    float2 uv = map_uv(in.uv, p);
    float2 pos = uv * p.src_size - 0.5;
    float3 ycc;
    if (use_nearest(p)) {
        ycc = fetch_ycc(tex, int2(floor(uv * p.src_size)), p.flags);
    } else {
        int2 q = int2(floor(pos));
        float2 f = fract(pos);
        float3 a = fetch_ycc(tex, q, p.flags);
        float3 b = fetch_ycc(tex, q + int2(1, 0), p.flags);
        float3 c = fetch_ycc(tex, q + int2(0, 1), p.flags);
        float3 d = fetch_ycc(tex, q + int2(1, 1), p.flags);
        ycc = mix(mix(a, b, f.x), mix(c, d, f.x), f.y);
    }
    return float4(ycc_to_rgb(ycc.x, ycc.y, ycc.z, p.flags), 1.0);
}

// ------------------------------------------------------------------------------------------
// Latency stopwatch overlay: 7-digit millisecond counter (7-segment) plus two rows of
// 10 cells (10 ms and 100 ms steps), drawn in the same pass as the video so the value is
// exactly what was current when this frame was encoded. Film the screen in slow motion
// with the stopwatch visible both live and inside the captured picture (loopback): the
// difference is the glass-to-glass latency.

constant uint SEG[10] = {0x3Fu, 0x06u, 0x5Bu, 0x4Fu, 0x66u, 0x6Du, 0x7Du, 0x07u, 0x7Fu, 0x6Fu};

static bool in_rect(float2 p, float4 r) {
    return p.x >= r.x && p.x <= r.z && p.y >= r.y && p.y <= r.w;
}

// p in cell space: x 0..1, y 0..2 (top to bottom).
static bool seg_digit(float2 p, uint d) {
    uint m = SEG[d % 10u];
    float t = 0.17;
    bool on = false;
    on = on || (((m & 1u) != 0u) && in_rect(p, float4(t, 0.0, 1.0 - t, t)));               // a
    on = on || (((m & 2u) != 0u) && in_rect(p, float4(1.0 - t, t * 0.6, 1.0, 1.0 - t * 0.3))); // b
    on = on || (((m & 4u) != 0u) && in_rect(p, float4(1.0 - t, 1.0 + t * 0.3, 1.0, 2.0 - t * 0.6))); // c
    on = on || (((m & 8u) != 0u) && in_rect(p, float4(t, 2.0 - t, 1.0 - t, 2.0)));          // d
    on = on || (((m & 16u) != 0u) && in_rect(p, float4(0.0, 1.0 + t * 0.3, t, 2.0 - t * 0.6))); // e
    on = on || (((m & 32u) != 0u) && in_rect(p, float4(0.0, t * 0.6, t, 1.0 - t * 0.3)));  // f
    on = on || (((m & 64u) != 0u) && in_rect(p, float4(t, 1.0 - t * 0.5, 1.0 - t, 1.0 + t * 0.5))); // g
    return on;
}

fragment float4 fs_overlay(VOut in [[stage_in]], constant Overlay& o [[buffer(0)]]) {
    // Design space 560 x 160.
    float2 p = in.uv * float2(560.0, 160.0);
    float4 bg = float4(0.0, 0.0, 0.0, 0.82);

    // Digits: 7 cells of 44 x 80 starting at (20, 14), pitch 56.
    uint ms = o.ms;
    for (uint i = 0u; i < 7u; i++) {
        float x0 = 20.0 + float(i) * 56.0;
        float2 c = float2((p.x - x0) / 44.0, (p.y - 14.0) / 40.0);
        if (c.x >= 0.0 && c.x <= 1.0 && c.y >= 0.0 && c.y <= 2.0) {
            uint div = 1u;
            for (uint k = 0u; k < 6u - i; k++) { div *= 10u; }
            uint d = (ms / div) % 10u;
            return seg_digit(c, d) ? float4(1.0, 1.0, 1.0, 1.0) : bg;
        }
    }
    // "ms" marker: small square after the digits.
    if (in_rect(p, float4(420.0, 78.0, 432.0, 94.0))) {
        return float4(0.6, 0.6, 0.6, 1.0);
    }
    // Frame parity blip (changes every presented frame).
    if (in_rect(p, float4(470.0, 14.0, 540.0, 94.0))) {
        bool odd = (o.frame & 1u) != 0u;
        return odd ? float4(1.0, 1.0, 1.0, 1.0) : float4(0.15, 0.15, 0.15, 1.0);
    }
    // Two rows of 10 cells: row 0 = (ms / 10) % 10, row 1 = (ms / 100) % 10.
    for (uint row = 0u; row < 2u; row++) {
        float y0 = 106.0 + float(row) * 26.0;
        if (p.y >= y0 && p.y <= y0 + 20.0) {
            float cx = (p.x - 20.0) / 52.0;
            uint cell = uint(max(cx, 0.0));
            float within = fract(cx) * 52.0;
            if (cx >= 0.0 && cell < 10u && within <= 46.0) {
                uint lit = row == 0u ? (ms / 10u) % 10u : (ms / 100u) % 10u;
                if (cell == lit) {
                    return row == 0u ? float4(0.2, 1.0, 0.35, 1.0) : float4(1.0, 0.8, 0.2, 1.0);
                }
                return float4(0.22, 0.22, 0.22, 1.0);
            }
        }
    }
    return bg;
}
