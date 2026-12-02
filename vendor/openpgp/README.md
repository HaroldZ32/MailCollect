# OpenPGP dependency sources

| Library | Crate archive SHA-256 | Upstream git object |
| --- | --- | --- |
| `sequoia-openpgp 2.5.1` | `6a34b9872c1b2fb964545df58e41927a705f7f7ed06db2a592d95502d58eb18d` | `f353d7064b8d70be8716e258f92bdafab476f845` |
| `buffered-reader 1.4.1` | `c7531a07caf83a3fa3b47a233b437ee7910cccfb688555d224338295a0a64fcc` | `46d2adce3d88313a419b6a3d414909535c79e4aa` |

The complete published crate archives from crates.io are reproduced here. The upstream effective license was GNU Library General Public License version 2 or later. The copies in this directory are redistributed under the ordinary GNU General Public License version 3, using the election expressly given for each copy by section 3 of that upstream license. The original grant and notices are preserved unmodified as `UPSTREAM-LGPL-2.0.txt`. The operative election and complete GPL text are in each `LICENSE.txt`. Historical changelog and original manifest entries are preserved as upstream provenance. The executable source is unchanged. Do not apply this election to other copies of the libraries.

Ship or offer corresponding machine-readable source for the complete released program under GPLv3 §6, with both dependency directories, original notices and grants, manifests, build and installer scripts, and locked dependency and toolchain instructions. Because this particular copy is elected under the ordinary GPL, the LGPL's alternative relink mechanism is not the distribution path. The reproducible source distribution must let recipients rebuild the complete statically linked program. Sequoia uses the vendored OpenSSL 3.6 backend through `openssl-sys`. Its upstream Apache-2.0 notice is carried by the pinned OpenSSL source package and must accompany the redistributed installer notices.

- Sequoia project and source: https://gitlab.com/sequoia-pgp/sequoia
- Published sources: https://crates.io/crates/sequoia-openpgp/2.5.1 and https://crates.io/crates/buffered-reader/1.4.1
