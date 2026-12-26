# Comparison with the C++ version

`recordings/` holds what the C++ programs did in a list of scenarios. The tests run the Rust
programs through the same scenarios and compare. No C++ build is needed for that.

To record again, build the C++ version in `build/cpp` (see `REFERENCE.md`) and run:

    cargo xtask record

Where this port differs on purpose, `<name>.rust.txt` holds the expected result, next to the
recording `<name>.txt`. Create it with
`cargo xtask accept <name>` and read it before committing. Every such file needs an entry in `DIFFERENCES.md`.
