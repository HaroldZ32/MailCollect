"""License and provenance files whose installed bytes are part of the receipt."""

from typing import Final

LICENSES: Final[dict[str, str]] = {
    'GPL-3.0.txt': 'LICENSE',
    'THIRD-PARTY.md': 'packaging/licenses/THIRD-PARTY.md',
    'Noto-Sans-CJK-NOTICE.md': 'crates/mc-app/assets/fonts/NOTICE.md',
    'Noto-Sans-CJK-OFL.txt': 'crates/mc-app/assets/fonts/OFL.txt',
    'OpenSSL-3.6.3.txt': 'packaging/licenses/OpenSSL-3.6.3.txt',
    'Sequoia-OpenPGP-GPLv3.txt': 'vendor/openpgp/sequoia-openpgp-2.5.1/LICENSE.txt',
    'Sequoia-OpenPGP-upstream-LGPLv2.txt': 'vendor/openpgp/sequoia-openpgp-2.5.1/UPSTREAM-LGPL-2.0.txt',
    'buffered-reader-GPLv3.txt': 'vendor/openpgp/buffered-reader-1.4.1/LICENSE.txt',
    'buffered-reader-upstream-LGPLv2.txt': 'vendor/openpgp/buffered-reader-1.4.1/UPSTREAM-LGPL-2.0.txt',
    'async-imap-Apache-2.0.txt': 'vendor/async-imap/LICENSE-APACHE',
    'async-imap-MIT.txt': 'vendor/async-imap/LICENSE-MIT',
    'cosmic-text-Apache-2.0.txt': 'vendor/font-migration/cosmic-text-0.15.0/LICENSE-APACHE',
    'cosmic-text-MIT.txt': 'vendor/font-migration/cosmic-text-0.15.0/LICENSE-MIT',
    'iced-winit-MIT.txt': 'vendor/font-migration/iced_winit-0.14.1/LICENSE',
}
