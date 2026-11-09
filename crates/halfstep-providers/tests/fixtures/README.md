# Public test fixtures

`pixel.png` is a synthetic 1 × 1 RGB PNG, color `#2572c5`. It was generated with Python's standard-library `struct` and `zlib` modules: PNG signature, an 8-bit RGB IHDR, a zlib-compressed scanline `00 25 72 c5`, and IEND, with CRC32 for each chunk. It contains no user data or metadata.

`id-token-test-only.pem` is a public, test-only signing key for offline identity-token verification fixtures. It is not an application credential.

`wide.png` (8001 x 1) and `many-image.png` (3001 x 1) and `patch-limit.png` (5600 x 5600) are generated solid-color PNGs for provider dimension and patch-limit tests. They contain no user data.
