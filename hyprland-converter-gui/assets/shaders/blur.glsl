// The 9x9 mean of the error (the outside of the tile does not count), made in
// shared memory for the pixels of a workgroup of T x T input pixels and one more
// all round: soft[1..T][1..T] are the pixels themselves.
layout(binding = 2) readonly buffer Error { vec4 e[]; };
#ifndef T
#define T 16
#endif
#define EN (T + 10)
#define SN (T + 2)
shared float ev[EN * EN * 3];
shared float hv[EN * SN * 3];
shared float soft[SN * SN * 3];

// (bx0, by0): first pixel of the workgroup in the bordered tile.
void blur(int bx0, int by0) {
    const int n = int(gl_WorkGroupSize.x * gl_WorkGroupSize.y);
    for (int i = int(gl_LocalInvocationIndex); i < EN * EN; i += n) {
        int x = bx0 - 5 + i % EN, y = by0 - 5 + i / EN;
        vec3 v = vec3(0.0);
        if (x >= 0 && y >= 0 && x < int(p.w) && y < int(p.h)) v = e[uint(y) * p.w + uint(x)].rgb;
        ev[i * 3] = v.r; ev[i * 3 + 1] = v.g; ev[i * 3 + 2] = v.b;
    }
    barrier();
    for (int i = int(gl_LocalInvocationIndex); i < EN * SN; i += n) {
        int row = i / SN, col = i % SN;
        int c = clamp(bx0 - 1 + col, 0, int(p.w) - 1);
        int lo = max(c - 4, 0), hi = min(c + 4, int(p.w) - 1);
        vec3 s = vec3(0.0);
        // columns beyond the loaded region hold nothing that is used
        for (int x = lo; x <= hi; x++) {
            int k = (row * EN + clamp(x - (bx0 - 5), 0, EN - 1)) * 3;
            s += vec3(ev[k], ev[k + 1], ev[k + 2]);
        }
        s /= float(hi - lo + 1);
        hv[i * 3] = s.r; hv[i * 3 + 1] = s.g; hv[i * 3 + 2] = s.b;
    }
    barrier();
    for (int i = int(gl_LocalInvocationIndex); i < SN * SN; i += n) {
        int row = i / SN, col = i % SN;
        int c = clamp(by0 - 1 + row, 0, int(p.h) - 1);
        int lo = max(c - 4, 0), hi = min(c + 4, int(p.h) - 1);
        vec3 s = vec3(0.0);
        for (int y = lo; y <= hi; y++) {
            int k = (clamp(y - (by0 - 5), 0, EN - 1) * SN + col) * 3;
            s += vec3(hv[k], hv[k + 1], hv[k + 2]);
        }
        s /= float(hi - lo + 1);
        soft[i * 3] = s.r; soft[i * 3 + 1] = s.g; soft[i * 3 + 2] = s.b;
    }
    barrier();
}
vec3 soft_at(int col, int row) {
    int k = (row * SN + col) * 3;
    return vec3(soft[k], soft[k + 1], soft[k + 2]);
}
// The blurred error enlarged (bilinear, half-pixel centres) for output pixel
// (j, i) of the input pixel at local (lx, ly).
vec3 bias_at(uint lx, uint ly, uint j, uint i) {
    float fx = (float(j) + 0.5) / float(SCALE) - 0.5;
    float fy = (float(i) + 0.5) / float(SCALE) - 0.5;
    int x0 = int(lx) + 1, y0 = int(ly) + 1;
    if (fx < 0.0) { x0 -= 1; fx += 1.0; }
    if (fy < 0.0) { y0 -= 1; fy += 1.0; }
    vec3 top = soft_at(x0, y0) * (1.0 - fx) + soft_at(x0 + 1, y0) * fx;
    vec3 bottom = soft_at(x0, y0 + 1) * (1.0 - fx) + soft_at(x0 + 1, y0 + 1) * fx;
    return top * (1.0 - fy) + bottom * fy;
}
