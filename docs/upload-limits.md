# Upload limits

The server writes each encrypted upload to a private scratch file under `tmp` in its data directory, checks the request signature, then copies the chunks to file storage or S3. These limits bound that scratch space and the number of open files.

| Setting | Default | Meaning |
| --- | --- | --- |
| `FSYNC_UPLOAD_SPOOL_SIZE` | `2GiB` | Scratch space reserved by all uploads together. At least `64MiB`. One account's concurrent uploads can reserve at most half. A single request can use more when the account has no other upload in progress. |
| `FSYNC_UPLOAD_MAX_CONCURRENT` | `256` | Uploads in progress across all accounts. |
| `FSYNC_UPLOAD_MAX_PER_ACCOUNT` | `32` | Uploads in progress for one account, across its devices and spaces. The bundled browser and native clients use up to four per space. |
| `FSYNC_UPLOAD_IDLE_TIMEOUT_SECS` | `30` | An upload fails unless it delivers another 64 KiB, or finishes, within this time. |

Drive and the standalone server both read these variables. The standalone server also accepts `spool_size`, `max_concurrent`, `max_per_account` and `idle_timeout_secs` in the `[uploads]` section of its configuration file. An empty variable keeps the default. An invalid value prevents startup.

**The limits apply to each process.** Give every replica its own scratch volume with room for the whole spool size, plus a margin for other temporary files. With file storage or NFS the scratch files share the data volume. If scratch space is backed by memory, such as a tmpfs, count the spool size toward the memory limit.

## When a limit is reached

A request reserves its declared `Content-Length`, up to the size of its storage reservation, before the server reads the body. Without a declared length it reserves the whole remaining storage reservation. The space becomes available again after the scratch file is removed, including when the client disconnects.

Open **Instance** in the admin console and expand the server to see active requests, scratch bytes reserved, waiting requests, rejected bodies still being read and the total declined since startup. These are local to each server.

An upload over a limit waits up to five seconds for space. A full waiting queue fails immediately. The first two responses below include `Retry-After`.

| Response | Reason |
| --- | --- |
| 429 `rate_limited` | The account has too many uploads or too much scratch space in progress. |
| 503 `unavailable` | The process is at capacity, the disk is full or the upload stalled. |
| 413 `batch_too_large` | The request can never fit in the configured spool size. Send fewer chunks, or declare the length. |

The bundled clients keep pending files and retry the first two automatically. Retry an interrupted upload with the same storage reservation. Honor `Retry-After` when the server is busy. A temporary error can arrive before the server has read the full request. If the server has already released the reservation, it answers the retry with `invalid_request` or `reservation_exceeded`. Get a new reservation in that case.

To return unused quota promptly, the server can spend up to five more seconds reading and authenticating a declined body with a declared length up to 64 MiB. This uses a bounded waiting slot and no scratch disk. An incomplete, oversized or unsigned request cannot authorize a release. A later upload can use the same reservation. Otherwise unused quota returns when it expires. Clients may see a connection reset if the response arrives before they finish sending the body.

Repeated 503 responses with free disk space suggest slow file or object storage. Each upload keeps its scratch file until its chunks are stored. Check storage latency before raising the limits.
