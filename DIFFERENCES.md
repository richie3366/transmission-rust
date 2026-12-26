# Differences from the C++ version

Each entry is a deliberate change in behaviour. Anything else that differs is a bug.

| Area | C++ behaviour | Rust behaviour |
|---|---|---|
| MIME types | `x_b`, `x_t`, `x32` and `x3d` files are reported as `application/octet-stream` because the lookup table is not sorted | Their real type is returned |
