# C++ reference

The behaviour of this port is defined by the C++ Transmission tree at:

- Repository: https://github.com/transmission/transmission.git
- Commit: `f2eae34dff59988ae8367a416482ae5e65e08066` (4.2.0-dev)

To recreate it, from the repository root:

    git clone https://github.com/transmission/transmission.git
    git -C transmission checkout f2eae34dff59988ae8367a416482ae5e65e08066
    git -C transmission submodule update --init --recursive

`transmission/` is ignored by git and is never modified.
Build output for it goes to `build/`.
