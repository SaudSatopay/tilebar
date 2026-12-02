// Refracting glass behind the dock (v2 spec §5.1 step 4), ported from the glass spike.
// Five full-screen-triangle passes over the ~1.5k x 124 px crop:
//   1-2. separable Gaussian, sigma = the glass blur      (src -> tmp -> blurA)
//   3-4. separable Gaussian, sigma = the softer tile blur (src -> tmp -> blurB)
//   5.   at dock size: rounded-rect alpha, rim refraction, dispersion, saturation, tint, rim light,
//        inner-side highlight, and blurB under the tiles. Output premultiplied.
// All lengths are physical px; Rust scales the knobs with the dock's height.

cbuffer P : register(b0) {
  float2 srcSize; float2 dockSize;   // crop size, dock size
  float2 margin;  float2 dir;        // crop margin around the dock; blur direction (passes 1-4)
  float4 valid;                      // the on-monitor part of the crop (crop px): l, t, r, b
  float4 tint;                       // rgb (0..1) + alpha
  float radius; float bevel; float refractPx; float sigma;
  float rim; float sat; float edgeSharp; float tileRadius;
  float highlight; float tileCount;
  float growTop; float growBottom;   // the outline grows this far past the dock's top / bottom
  float inner; float3 pad0;          // the side facing the screen: -1 top, +1 bottom
  float4 tiles[16];                  // tile rects in dock px: l, t, r, b
};

Texture2D tex0 : register(t0);   // blur passes: the input; final pass: blurA
Texture2D tex1 : register(t1);   // final pass: the unblurred crop
Texture2D tex2 : register(t2);   // final pass: blurB (under tiles)
SamplerState samp : register(s0);

struct VSOut { float4 pos : SV_Position; };

VSOut vs_main(uint id : SV_VertexID) {
  VSOut o;
  float2 uv = float2((id << 1) & 2, id & 2);
  o.pos = float4(uv * float2(2, -2) + float2(-1, 1), 0, 1);
  return o;
}

float2 clampValid(float2 px) { return clamp(px, valid.xy + 0.5, valid.zw - 0.5); }
float3 fetchA(float2 px) { return tex0.SampleLevel(samp, clampValid(px) / srcSize, 0).rgb; }
float3 fetchSharp(float2 px) { return tex1.SampleLevel(samp, clampValid(px) / srcSize, 0).rgb; }
float3 fetchB(float2 px) { return tex2.SampleLevel(samp, clampValid(px) / srcSize, 0).rgb; }

// Separable Gaussian, linear-sampled (two texels per tap).
float4 ps_blur(VSOut i) : SV_Target {
  float2 p = i.pos.xy;
  float s2 = 2.0 * sigma * sigma;
  float3 acc = fetchA(p);
  float wsum = 1.0;
  int R = (int)ceil(sigma * 2.5);
  [loop] for (int k = 1; k <= R; k += 2) {
    float w0 = exp(-(k * k) / s2), w1 = exp(-((k + 1) * (k + 1)) / s2);
    float w = w0 + w1;
    float o = k + w1 / w;
    acc += (fetchA(p + dir * o) + fetchA(p - dir * o)) * w;
    wsum += 2.0 * w;
  }
  return float4(acc / wsum, 1);
}

float sdRR(float2 p, float2 b, float r) {
  float2 q = abs(p) - b + r;
  return length(max(q, 0)) + min(max(q.x, q.y), 0) - r;
}

// 1 inside a tile (anti-aliased rounded rect), 0 outside every tile.
float tileMask(float2 p) {
  float m = 0;
  int n = (int)tileCount;
  [loop] for (int k = 0; k < n; k++) {
    float4 t = tiles[k];
    float2 hb = (t.zw - t.xy) * 0.5;
    float d = sdRR(p - (t.xy + hb), hb, min(tileRadius, min(hb.x, hb.y)));
    m = max(m, saturate(0.5 - d));
  }
  return m;
}

float4 ps_final(VSOut i) : SV_Target {
  float2 p = i.pos.xy;
  // The outline: the dock rect, grown past the screen edge for the full-width bar, so the corners,
  // rim and refraction band on that side fall outside the window (square, flush with the edge).
  float2 lo = float2(0, -growTop);
  float2 hb = (float2(dockSize.x, dockSize.y + growBottom) - lo) * 0.5;
  float2 lp = p - (lo + hb);
  float d = sdRR(lp, hb, radius);
  float alpha = saturate(0.5 - d);                 // analytic AA of the rounded rect
  if (alpha <= 0) return float4(0, 0, 0, 0);
  float e = 1.0;
  float2 g = float2(sdRR(lp + float2(e, 0), hb, radius) - sdRR(lp - float2(e, 0), hb, radius),
                    sdRR(lp + float2(0, e), hb, radius) - sdRR(lp - float2(0, e), hb, radius));
  float2 n = g / max(length(g), 1e-4);             // outward SDF normal
  float depth = max(-d, 0);                        // px from the edge
  float t = saturate(1 - depth / bevel);
  float k = 1 - sqrt(saturate(1 - t * t));         // circular bevel: slope grows toward the rim
  float2 sp = p + margin + n * (refractPx * k);    // the rim samples the backdrop from outside
  float2 dsp = n * (k * 1.5);                      // faint dispersion at the rim
  float3 col = float3(fetchA(sp + dsp).r, fetchA(sp).g, fetchA(sp - dsp).b);
  // Softer under tiles: blend in the wider blur where a tile sits.
  float tm = tileMask(p);
  if (tm > 0) {
    float3 soft = float3(fetchB(sp + dsp).r, fetchB(sp).g, fetchB(sp - dsp).b);
    col = lerp(col, soft, tm);
  }
  // Toward the rim, mix in the unblurred backdrop so the bend reads as a lens edge.
  float3 sharp = float3(fetchSharp(sp + dsp).r, fetchSharp(sp).g, fetchSharp(sp - dsp).b);
  col = lerp(col, sharp, edgeSharp * smoothstep(0.15, 0.9, k));
  float l = dot(col, float3(0.2126, 0.7152, 0.0722));
  col = lerp(l.xxx, col, sat);
  col = lerp(col, tint.rgb, tint.a);
  float rimLine = saturate(1.0 - abs(depth - 0.75));
  // Lit from the inner side's left (the top-left, except a full-width top dock's bottom-left).
  float light = 0.35 + 0.65 * saturate(dot(n, normalize(float2(-0.35, inner))));
  col += rim * rimLine * light;
  col += highlight * saturate(1 - depth / 7) * saturate(inner * n.y);
  return float4(saturate(col) * alpha, alpha);     // premultiplied
}
