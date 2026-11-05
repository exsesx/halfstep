# Public test fixtures

`pixel.png` is a synthetic 1 × 1 RGB PNG, color `#2572c5`. It was generated with Python's standard-library `struct` and `zlib` modules: PNG signature, an 8-bit RGB IHDR, a zlib-compressed scanline `00 25 72 c5`, and IEND, with CRC32 for each chunk. It contains no user data or metadata.

The existing `id-token-test-only.pem` is a public, test-only signing key for offline identity-token verification fixtures. It is not an application credential.
