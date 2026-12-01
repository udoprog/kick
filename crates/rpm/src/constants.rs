use bitflags::bitflags;

/// RPM lead magic bytes.
pub(crate) const RPM_MAGIC: [u8; 4] = [0xed, 0xab, 0xee, 0xdb];

/// RPM header magic bytes.
pub(crate) const HEADER_MAGIC: [u8; 3] = [0x8e, 0xad, 0xe8];

/// Size in bytes of each header index entry.
pub(crate) const INDEX_ENTRY_SIZE: u32 = 16;

/// Digest algorithm identifier for SHA-256 (PGP hash algorithm 8).
pub(crate) const DIGEST_ALGO_SHA256: u32 = 8;

/// Default reserved space in signature header (4096 + 32 bytes).
pub(crate) const DEFAULT_RESERVED_SPACE: u32 = 4128;

// Header tags (subset used when building binary RPM v4 packages).
pub(crate) const RPMTAG_HEADERIMMUTABLE: u32 = 63;
pub(crate) const RPMTAG_HEADERI18NTABLE: u32 = 100;
pub(crate) const RPMTAG_NAME: u32 = 1000;
pub(crate) const RPMTAG_VERSION: u32 = 1001;
pub(crate) const RPMTAG_RELEASE: u32 = 1002;
pub(crate) const RPMTAG_SUMMARY: u32 = 1004;
pub(crate) const RPMTAG_DESCRIPTION: u32 = 1005;
pub(crate) const RPMTAG_BUILDTIME: u32 = 1006;
pub(crate) const RPMTAG_SIZE: u32 = 1009;
pub(crate) const RPMTAG_LICENSE: u32 = 1014;
pub(crate) const RPMTAG_GROUP: u32 = 1016;
pub(crate) const RPMTAG_OS: u32 = 1021;
pub(crate) const RPMTAG_ARCH: u32 = 1022;
pub(crate) const RPMTAG_FILESIZES: u32 = 1028;
pub(crate) const RPMTAG_FILEMODES: u32 = 1030;
pub(crate) const RPMTAG_FILERDEVS: u32 = 1033;
pub(crate) const RPMTAG_FILEMTIMES: u32 = 1034;
pub(crate) const RPMTAG_FILEDIGESTS: u32 = 1035;
pub(crate) const RPMTAG_FILELINKTOS: u32 = 1036;
pub(crate) const RPMTAG_FILEFLAGS: u32 = 1037;
pub(crate) const RPMTAG_FILEUSERNAME: u32 = 1039;
pub(crate) const RPMTAG_FILEGROUPNAME: u32 = 1040;
pub(crate) const RPMTAG_SOURCERPM: u32 = 1044;
pub(crate) const RPMTAG_FILEVERIFYFLAGS: u32 = 1045;
pub(crate) const RPMTAG_PROVIDENAME: u32 = 1047;
pub(crate) const RPMTAG_REQUIREFLAGS: u32 = 1048;
pub(crate) const RPMTAG_REQUIRENAME: u32 = 1049;
pub(crate) const RPMTAG_REQUIREVERSION: u32 = 1050;
pub(crate) const RPMTAG_RPMVERSION: u32 = 1064;
pub(crate) const RPMTAG_FILEDEVICES: u32 = 1095;
pub(crate) const RPMTAG_FILEINODES: u32 = 1096;
pub(crate) const RPMTAG_FILELANGS: u32 = 1097;
pub(crate) const RPMTAG_PROVIDEFLAGS: u32 = 1112;
pub(crate) const RPMTAG_PROVIDEVERSION: u32 = 1113;
pub(crate) const RPMTAG_DIRINDEXES: u32 = 1116;
pub(crate) const RPMTAG_BASENAMES: u32 = 1117;
pub(crate) const RPMTAG_DIRNAMES: u32 = 1118;
pub(crate) const RPMTAG_PAYLOADFORMAT: u32 = 1124;
pub(crate) const RPMTAG_PAYLOADCOMPRESSOR: u32 = 1125;
pub(crate) const RPMTAG_PAYLOADFLAGS: u32 = 1126;
pub(crate) const RPMTAG_LONGFILESIZES: u32 = 5008;
pub(crate) const RPMTAG_LONGSIZE: u32 = 5009;
pub(crate) const RPMTAG_FILEDIGESTALGO: u32 = 5011;
pub(crate) const RPMTAG_ENCODING: u32 = 5062;
pub(crate) const RPMTAG_PAYLOADSHA256: u32 = 5092;
pub(crate) const RPMTAG_PAYLOADSHA256ALGO: u32 = 5093;
pub(crate) const RPMTAG_PAYLOADSHA256ALT: u32 = 5097;

// Signature header tags.
pub(crate) const HEADER_SIGNATURES: u32 = 62;
pub(crate) const RPMSIGTAG_SHA1: u32 = 269;
pub(crate) const RPMSIGTAG_LONGSIZE: u32 = 270;
pub(crate) const RPMSIGTAG_SHA256: u32 = 273;
pub(crate) const RPMSIGTAG_SIZE: u32 = 1000;
pub(crate) const RPMSIGTAG_RESERVEDSPACE: u32 = 1008;

/// Default file verify flags (all 32 bits set, matching RPM convention).
pub(crate) const FILE_VERIFY_ALL_FLAGS: u32 = u32::MAX;

bitflags! {
    #[derive(Copy, Clone, Debug, Eq, Hash, PartialEq)]
    pub(crate) struct DependencyFlags: u32 {
        const ANY = 0;
        const LESS = 1 << 1;
        const GREATER = 1 << 2;
        const EQUAL = 1 << 3;
        const LE = Self::LESS.bits() | Self::EQUAL.bits();
        const GE = Self::GREATER.bits() | Self::EQUAL.bits();
        const RPMLIB = 1 << 24;
    }
}
