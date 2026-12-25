// Push constants shared by all the passes (words, in this order).
layout(push_constant) uniform Push {
    uint fw, fh, step_, channels;   // the source: size, samples per pixel, 1 or 3 of them used
    uint cx, cy;                    // the tile's place in the source
    uint left, top;                 // its borders
    uint w, h;                      // the tile with its borders: multiples of 16 and of 8
    uint tw, th;                    // the tile without them
    uint stride;                    // pixels from row to row in the layer buffers: w + 2
    uint plane;                     // pixels in a plane of 16 channels: stride * (h + 2)
} p;

// The layer buffers (A and B) hold 16-bit floats in 4 planes of 16 channels after
// each other, with a ring of one pixel of zeros around the picture. Channel c of
// pixel (x, y) is at element LAYER(c, x, y), so the 16 pixels of a row and 16
// channels are 512 bytes in a row, and a matrix of them loads with stride 16.
#define LAYER(c, x, y) ((((c) / 16) * p.plane + ((y) + 1) * p.stride + (x) + 1) * 16 + (c) % 16)
