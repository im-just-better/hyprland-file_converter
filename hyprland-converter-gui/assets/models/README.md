# Upscaling models

Both are SRVGGNetCompact networks by Philip Hofmann (Helaman), licensed
[CC-BY-4.0](https://creativecommons.org/licenses/by/4.0/). Two
things were changed. The PyTorch weights were stored as 16-bit floats for
[ncnn](https://github.com/Tencent/ncnn). And the last layers of the `.param`
files (`shrink` to `correct`) are new: the networks make everything about one
level darker, so the result is shrunk again, compared with the source, and the
smoothed difference is added. Flat colors come out exactly as they went in.
These layers have `31=1` (no 16-bit arithmetic): the card would calculate
coordinates in 16 bits too, which drew stripes far from the top left.

| File | Model | SHA-256 of the original `.pth` |
|---|---|---|
| `upscale-2x` | [2xNomosUni_compact_multijpg](https://openmodeldb.info/models/2x-NomosUni-compact-multijpg) | `94dafc934ff7e6a68e561a246e24ae03866767648aafa7c22496b5ce5e86e1cd` |
| `upscale-4x` | [4xLSDIRCompactC3](https://openmodeldb.info/models/4x-LSDIRCompactC3) | `a330cac38d956c7c3d98cd477f51b9f69df0f92f6c04d6f22998370718f846b9` |
