# Third-party notices

Halfstep's own code is licensed under Apache-2.0. The compiled app links Rust crates
that keep their own licenses (mostly MIT, Apache-2.0, BSD and ISC, plus an MPL-2.0
crate).

`mise run package` generates the complete notices from `Cargo.lock` and ships them in
the app; Settings > About > Acknowledgements opens them. To read them without building:

```sh
python3 scripts/third-party-notices.py --output dist/THIRD_PARTY_NOTICES.md
```
