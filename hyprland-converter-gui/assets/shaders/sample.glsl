// The source, as packed samples read as 32-bit words (no 8/16-bit storage needed).
layout(binding = 0) readonly buffer Source { uint words[]; };
#ifndef BITS
#define BITS 8
#endif
const float UNIT = 1.0 / float((1u << BITS) - 1u);
uint sample_at(uint i) {
#if BITS == 8
    return bitfieldExtract(words[i >> 2], int(i & 3u) * 8, 8);
#else
    return bitfieldExtract(words[i >> 1], int(i & 1u) * 16, 16);
#endif
}
// The pixel of the source that is at (x, y) of the bordered tile. Where the frame
// ends the outermost pixel repeats, as the processor's kernel does.
uvec3 source_pixel(int x, int y) {
    uint fx = uint(clamp(int(p.cx) + x - int(p.left), 0, int(p.fw) - 1));
    uint fy = uint(clamp(int(p.cy) + y - int(p.top), 0, int(p.fh) - 1));
    uint at = (fy * p.fw + fx) * p.step_;
    if (p.channels == 1u) return uvec3(sample_at(at));
    return uvec3(sample_at(at), sample_at(at + 1u), sample_at(at + 2u));
}
