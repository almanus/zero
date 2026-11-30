// Zero video shaders (compiled at runtime with D3DCompile, d3dcompiler_47).
//
// One full-viewport triangle; the viewport is the destination rectangle, so letterboxing is
// a clear + viewport. Single pass: fetch YCbCr from the raw capture texture(s), filter
// (bilinear / nearest / sharp-bilinear) in YCbCr, optional luma unsharp mask, BT.709 -> RGB.
//
// Defines:
//   PACKED422 = 1  YUY2/UYVY uploaded as R8G8B8A8 of width/2 (texel = Y0 U Y1 V)
//   PACKED422 = 0  NV12 uploaded as R8 (luma) + R8G8 (interleaved chroma, half size)
//   SHARPEN   = 0/1

cbuffer Params : register(b0)
{
    float2 srcSize;   // visible luma size in pixels
    float2 dstSize;   // destination rect size in pixels
    float  yOffset;   // 16/255 (limited) or 0 (full)
    float  yScale;    // 255/219 (limited) or 1
    float  cScale;    // 255/224 (limited) or 1
    float  sharpen;   // 0..1
    float2 prescale;  // sharp-bilinear integer prescale (>= 1)
    int    filter;    // 0 = bilinear, 1 = nearest, 2 = sharp bilinear
    int    uyvy;      // packed byte order: 0 = YUY2, 1 = UYVY
};

Texture2D<float4> texA : register(t0);
Texture2D<float2> texB : register(t1);
SamplerState linearClamp : register(s0);

struct VSOut
{
    float4 pos : SV_Position;
    float2 uv  : TEXCOORD0;
};

VSOut vs_main(uint id : SV_VertexID)
{
    VSOut o;
    float2 t = float2((id << 1) & 2, id & 2);
    o.pos = float4(t * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
    o.uv = t;
    return o;
}

#if PACKED422
float4 texel422(int x, int y)
{
    float4 t = texA.Load(int3(x, y, 0));
    return uyvy != 0 ? t.grab : t; // UYVY (U Y0 V Y1) -> (Y0 U Y1 V)
}

float lumaAt(int2 p)
{
    p = clamp(p, int2(0, 0), int2(srcSize) - 1);
    float4 t = texel422(p.x >> 1, p.y);
    return (p.x & 1) ? t.b : t.r;
}

float3 yuvAt(int2 p)
{
    int2 sz = int2(srcSize);
    p = clamp(p, int2(0, 0), sz - 1);
    int tx = p.x >> 1;
    float4 t = texel422(tx, p.y);
    float y = (p.x & 1) ? t.b : t.r;
    float2 c = t.ga;
    [branch] if (p.x & 1)
    {
        // Chroma is co-sited with the even pixel: interpolate for odd pixels.
        float4 t2 = texel422(min(tx + 1, (sz.x >> 1) - 1), p.y);
        c = 0.5 * (c + t2.ga);
    }
    return float3(y, c);
}
#else
float lumaAt(int2 p)
{
    p = clamp(p, int2(0, 0), int2(srcSize) - 1);
    return texA.Load(int3(p, 0)).r;
}

float3 yuvAt(int2 p)
{
    p = clamp(p, int2(0, 0), int2(srcSize) - 1);
    float y = texA.Load(int3(p, 0)).r;
    float2 c = texB.SampleLevel(linearClamp, (float2(p) + 0.5) / srcSize, 0);
    return float3(y, c);
}
#endif

float3 bilinear(float2 p)
{
    float2 q = p - 0.5;
    float2 f = frac(q);
    int2 i = int2(floor(q));
    float3 a = yuvAt(i);
    float3 b = yuvAt(i + int2(1, 0));
    float3 c = yuvAt(i + int2(0, 1));
    float3 d = yuvAt(i + int2(1, 1));
    return lerp(lerp(a, b, f.x), lerp(c, d, f.x), f.y);
}

float3 sampleYuv(float2 p)
{
    [branch] if (filter == 1)
    {
        return yuvAt(int2(floor(p)));
    }
    [branch] if (filter == 2)
    {
        // Sharp bilinear: integer prescale (nearest) followed by bilinear for the remainder.
        float2 fl = floor(p);
        float2 cd = (p - fl) - 0.5;
        float2 range = 0.5 - 0.5 / prescale;
        float2 f = (cd - clamp(cd, -range, range)) * prescale + 0.5;
        return bilinear(fl + f);
    }
    return bilinear(p);
}

#if SHARPEN
float bilinearY(float2 p)
{
    float2 q = p - 0.5;
    float2 f = frac(q);
    int2 i = int2(floor(q));
    float a = lumaAt(i);
    float b = lumaAt(i + int2(1, 0));
    float c = lumaAt(i + int2(0, 1));
    float d = lumaAt(i + int2(1, 1));
    return lerp(lerp(a, b, f.x), lerp(c, d, f.x), f.y);
}
#endif

float3 toRgb(float3 yuv)
{
    float y = (yuv.x - yOffset) * yScale;
    float cb = (yuv.y - 128.0 / 255.0) * cScale;
    float cr = (yuv.z - 128.0 / 255.0) * cScale;
    // ITU-R BT.709
    return saturate(float3(y + 1.5748 * cr, y - 0.187324 * cb - 0.468124 * cr, y + 1.8556 * cb));
}

float4 ps_main(VSOut i) : SV_Target
{
    float2 p = i.uv * srcSize;
    float3 c = sampleYuv(p);
#if SHARPEN
    float blur = 0.25 * (bilinearY(p + float2(1.0, 0.0)) + bilinearY(p - float2(1.0, 0.0)) +
                         bilinearY(p + float2(0.0, 1.0)) + bilinearY(p - float2(0.0, 1.0)));
    c.x += sharpen * 1.2 * (c.x - blur);
#endif
    return float4(toRgb(c), 1.0);
}
