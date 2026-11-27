/** @mdrv/db — napi surface. Structured payloads travel as JSON strings. */

/**
 * query() returns an array of row OBJECTS keyed by column name:
 *   [{ id: 1, name: "alice" }, ...]  (empty array = no rows)
 *
 * Op mirrors (serde externally-tagged):
 *   { "Sql": { kind: "Insert"|"Upsert"|"Delete"|"Update", table, pk_col, columns, values, pk } }
 *   { "BlobPut": { hash_hex } }   { "BlobDrop": { hash_hex } }
 * Values: "Null" | { "Int": n } | { "Real": f } | { "Text": s } | { "Blob": base64 } | "Lsn"
 *   "Lsn" resolves to the entry's LSN at apply time (deterministic row id).
 * Insert = INSERT OR IGNORE. rows_changed counts YOUR rows + 1: every commit
 *   also updates the _mdrv.applied_lsn fence row in the same tx, so a
 *   successful single Insert reports 2 and a skipped (ignored) one reports 1,
 *   never 0. Conflict check for a single Insert: rows_changed === 1.
 * Upsert = INSERT OR REPLACE (full row); Update = partial SET by pk.
 */
export interface MutateRequest {
	actor: string
	ops: unknown[]
	idem_key?: string
	response?: string
}

export interface ExecuteOutcome {
	lsn: number
	rows_changed: number
	replayed_from_cache: boolean
	response?: string
}

export declare class MdrvDb {
	/** Opens (or creates) the data dir; uses <dir>/live when it exists (nested fleet layout; legacy flat dirs still open).
	 *  Blocks the JS thread until recovery-on-open is done. On unix the data dir is made owner-only (0700). */
	constructor(dataDir: string, name: string, fsyncEachWrite?: boolean)
	/** The constructor off the JS thread: recovery-on-open can take a while when there is a journal to replay.
	 *  Resolves with an open engine. Same arguments as the constructor. */
	static open(dataDir: string, name: string, fsyncEachWrite?: boolean): Promise<MdrvDb>
	execute(requestJson: string): Promise<string>
	/** Read-only: one SELECT or VALUES statement, bare or behind a WITH clause. Anything else is a usage error. */
	query(sql: string, paramsJson?: string): Promise<string>
	bootstrap(statementsJson: string): Promise<void>
	/** Whole-buffer stage for Op.BlobPut. Stream large files instead.
	 *  Returns a JSON string '{"hash":"<sha256 hex>","size":N}': parse it and
	 *  pass .hash as the BlobPut hash_hex. The address is SHA-256, not blake3. */
	putBlob(bytes: Uint8Array): Promise<string>
	/** Streaming upload for large blobs: begin → chunk… → finish (or abort). */
	blobPutBegin(): string
	blobPutChunk(id: string, bytes: Uint8Array): void
	blobPutFinish(id: string): Promise<string>
	blobPutAbort(id: string): void
	getBlobPath(hashHex: string): string | null
	/** Dumb delete of a blob (committed + staged). True when it existed. */
	deleteBlob(hashHex: string): Promise<boolean>
	report(level: number, event: string, dataJson?: string): void
	reportExport(sinceMs: number, limit?: number): Promise<string>
	/** Resolves with the manifest JSON. Writes wait for a backup; queries and status do not. */
	backup(destDir: string): Promise<string>
	verify(): Promise<string>
	checkpoint(compact?: boolean): Promise<string>
	readonly status: string
	close(): Promise<void>
}

/** BLAKE3 of a whole buffer as hex (Bun's CryptoHasher has no blake3). Pure, opens nothing.
 *  NOT the blob address: putBlob returns SHA-256 hex. */
export declare function blake3Hex(bytes: Uint8Array): string

/** Incremental BLAKE3 for input too large for one buffer (files): feed
 *  `update` in chunks of any size, `digest` equals blake3Hex of the whole input. */
export declare class Blake3 {
	constructor()
	update(bytes: Uint8Array): void
	/** Hex digest of everything fed so far. The hasher stays usable. */
	digest(): string
}
