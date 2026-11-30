# Evidence integrity receipts

Every verified evidence receipt reports `integrity_verification`. The top-level
`sha256` always contains the whole-object digest supplied by the client during
registration. The nested status says whether the store independently confirmed
that digest or only confirmed the uploaded bytes through the transfer protocol.

| Upload path | `storage_checksum.method` | `whole_object_sha256` | Confirmation |
| --- | --- | --- | --- |
| Single PUT | `provider_sha256_full_object` | `provider_verified` | The signed PUT binds the SHA-256; the server confirms the object-store HEAD size and SHA-256 match. |
| Multipart | `multipart_etag_part_md5` | `client_declared` | The server confirms each registered part size and MD5 against provider part receipts, verifies the final multipart ETag and object size. The ETag is not the whole-object SHA-256. |

`storage_checksum.value` is the lowercase hexadecimal full-object SHA-256 for
single PUT, and the exact unquoted provider ETag for multipart. A multipart
receipt does not assert that its client-declared whole-object SHA-256 was
recomputed from stored bytes. Consumers must preserve and display that
distinction; they must not treat the multipart ETag as a SHA-256 digest.

The review SDK labels multipart media as “whole-file SHA-256 client-declared;
multipart part checks confirmed” and labels single-PUT media as
“whole-file SHA-256 provider-verified.” Media validation remains a separate
state and does not upgrade checksum provenance.

Cloudflare R2 is the target S3-compatible provider. Its S3 `PutObject`
SHA-256 behavior must be exercised in provider qualification, as must
multipart part receipts, recovery after a lost completion response, and
receipt reconciliation. The current R2 contract uses the explicit multipart
part-MD5/ETag result and does not claim provider confirmation of full-object
SHA-256. See [qualification](qualification.md) and [deployment](deploying.md).
