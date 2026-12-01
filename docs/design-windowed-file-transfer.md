# Single-file read windows

A Web file-transfer connection can ask a native host to read one selected regular file in windows of 32 blocks. The browser chooses the destination with the save picker. It approves the host's header before granting the first window and waits for successful writes to the destination before granting another. Each uncompressed block contains at most 128 KiB, so the producer can read at most 4 MiB of distinct file data ahead of those writes. Use the existing buffered or pull-based transfer for a peer that omits the capability. [Browser streaming design](design-web-streaming-downloads.md)

## Negotiation and transfer

1. After a successful file-transfer login, an authorized host with file-export permission sends `FileResponse.windowed_read_supported = true`. An installed Windows service first needs a positive response from the CM on its connection's IPC socket. A file permission change can revoke the capability.
2. The peer sends `FileAction.open_windowed_read` with a fresh positive job ID, file number zero and the generic file type. Negotiated IDs increase for the life of the connection and may have gaps. One negotiated job can reserve the reader at a time. Ordinary file jobs may coexist.
3. The producer opens the requested file and sends the ordinary one-file directory header. Its sole entry has an empty name. Both the header and read use the same held file handle. Android document reads use the existing provider and descriptor lifecycle. The destination starts at byte zero and there is no digest exchange.
4. After validating the header, the peer sends `FileAction.next_read_window` with the job ID and `written_blocks = 0`. Each grant admits the next 32 nonempty blocks. The next value is 32, then 64, and so on. A duplicate grant does nothing. A premature or malformed grant fails the job. The producer charges a block before sending it to the peer or queuing it to IPC.
5. Empty block, done and error use their ordinary payloads. A file ending on block 32 needs grant 32 for the read that discovers EOF. The browser checks the announced length and waits for the destination's close operation before reporting success.

## Web receiver

The browser prefers negotiated reads on either relay transport when the top-level secure page exposes the save picker and writable file handles. Without negotiation, the picker uses the active pull relay for Linux, macOS and Android hosts. Other single-file downloads use the existing Blob path with its 128 MiB aggregate limit. A selection above that limit fails before requesting the file or opening a picker.

Capability belongs to the authenticated file-transfer connection. The browser clears it on permission loss, peer withdrawal or a new connection attempt. The streaming job also belongs to the account revision that started the file session. A picker result accepted after the job retires cannot start a read.

The browser allows 30 seconds for the header or for the next response while the producer has a window. It renews that deadline as file blocks arrive and clears it after receiving the full window. The destination keeps its own 30-second deadline for each write or close. Other traffic does not renew either deadline. A failed or cancelled job sends the ordinary cancel on its current connection, drops queued blocks and asks the writable to abort. A close already issued can still commit, and a retired job suppresses its completion event. The host reads from an open file handle, so a same-size source edit during the transfer can change the received bytes.

## Windows service and CM

File-transfer IPC logins from the service carry an optional `probe_windowed_read` field. A CM receiving that probe on a file-transfer login replies with `WindowedReadReady` on the same socket. This reply has no raw body. The CM may answer while approval is pending. The service waits for successful peer login, file permission and any required Windows session selection before advertising. Released services omit the probe. Released CMs ignore the extra JSON field, so a mixed installation continues with ordinary file reads.

The service forwards a new open, grant or stop as a separate IPC command carrying both IDs. The CM owns the open descriptor and the producer credit. The service independently counts the blocks sent to the peer and consumes each grant before forwarding it. During cancellation the service drops late data and refuses further grants. It holds the reader slot until the CM's ordered stopped acknowledgement, ordered terminal response or IPC disconnection. The acknowledgement uses the same FIFO as the data blocks, after production has stopped. A replacement file connection starts a fresh negotiation.

An installed Windows host with shared RDP can require a Windows session choice before file listing and capability advertisement. The existing Web file-transfer UI has no session chooser. Validate the Web path with a Windows service and CM that can proceed without that selection.

## Acceptance

The native read-loop test exercises the first grant, the exact 32-block boundary, duplicate and future grants, progress of an ordinary job behind a stalled job, and an empty file. The service state test covers the cancellation fence. A Windows serde test covers the optional probe in both login shapes. Older Web clients and native controllers ignore an unknown file-response field.

End-to-end acceptance needs a real direct host and a Windows service with its user-session CM. Stall a writable beyond a window, observe the sender stop at 32 distinct blocks, then resume and check the saved byte count and SHA-256. Cancel during a full window, revoke file permission, disconnect IPC and retry with a fresh job ID. Exercise the released CM/service combinations and a released controller with ordinary file transfers. Record the tested binaries and platforms separately from source and unit-test results.
