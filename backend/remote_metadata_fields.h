/* Shared provider metadata ABI. Both the backend and native test driver use it. */
#ifdef METADATA_STATUS
METADATA_STATUS(NONE, None, 0)
METADATA_STATUS(FOUND, Found, 1)
METADATA_STATUS(MISSING, Missing, 2)
METADATA_STATUS(INTERACTIVE, Interactive, 3)
METADATA_STATUS(CHALLENGE, Challenge, 4)
METADATA_STATUS(TIMEOUT, Timeout, 5)
METADATA_STATUS(NETWORK, Network, 6)
METADATA_STATUS(HTTP, Http, 7)
METADATA_STATUS(REDIRECT, Redirect, 8)
METADATA_STATUS(TOO_LARGE, TooLarge, 9)
METADATA_STATUS(NO_SIZE, NoSize, 10)
METADATA_STATUS(AMBIGUOUS, Ambiguous, 11)
METADATA_STATUS(UNSUPPORTED, Unsupported, 12)
METADATA_STATUS(ARCHIVE_LOGIN, ArchiveLogin, 13)
#endif

#ifdef METADATA_FIELD
METADATA_FIELD(RemoteMetadataStatus, status)
METADATA_FIELD(unsigned, confidence)
METADATA_FIELD(unsigned, candidate_count)
METADATA_FIELD(long, http_status)
METADATA_FIELD(bool, attempted)
METADATA_FIELD(bool, archive_requires_login)
METADATA_ARRAY(int64_t, candidates, 12)
METADATA_ARRAY(char, effective_host, 254)
METADATA_ARRAY(char, filename, 160)
METADATA_ARRAY(char, format, 24)
METADATA_ARRAY(char, compression, 16)
METADATA_FIELD(int64_t, size)
METADATA_FIELD(bool, exact)
#endif
