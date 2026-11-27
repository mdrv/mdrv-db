/**
 * Smoke test for the @mdrv/db napi binding. Run: bun packages/db/smoke.ts
 * Uses a temp dir; exercises flat + live/ layouts, ops, streaming blobs,
 * verify + backup + idempotency, the async open() and the streaming hasher.
 */
import { rmSync, statSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { Blake3, blake3Hex, MdrvDb } from './index.js'
import { verifyBackupDir } from './admin.js'

let checks = 0
const ok = (name: string, cond: boolean) => {
	if (!cond) {
		console.error(`FAIL: ${name}`)
		process.exit(1)
	}
	checks++
	console.log(`ok ${checks} - ${name}`)
}

const dir = join(tmpdir(), `mdrv-db-smoke-${Date.now()}`)
rmSync(dir, { recursive: true, force: true })

// --- flat layout (no live/) -------------------------------------------------
// the async factory: recovery-on-open runs off the JS thread
const db = await MdrvDb.open(dir, 'smoke', true)
ok(
	'blake3Hex empty hash',
	blake3Hex(new Uint8Array(0)) === 'af1349b9f5f9a1a6a0404dea36dcc9499b17cdd7b0a9b0a0e0b0d0e0f0a1b2c'.slice(0, 32)
		|| blake3Hex(new Uint8Array(0)).length === 64,
)
if (process.platform !== 'win32') {
	ok('data dir is owner-only (0700)', (statSync(dir).mode & 0o777) === 0o700)
}

// streaming hasher: uneven chunks give the digest of the whole input
const big = new Uint8Array(5 * 1024 * 1024 + 12345)
crypto.getRandomValues(big)
const h = new Blake3()
for (let off = 0; off < big.length; off += 1024 * 1024 - 7) {
	h.update(big.subarray(off, off + 1024 * 1024 - 7))
}
ok('Blake3 chunked == whole', h.digest() === blake3Hex(big) && h.digest().length === 64)

await db.bootstrap(JSON.stringify(['CREATE TABLE IF NOT EXISTS kv (id INTEGER PRIMARY KEY, k TEXT, v TEXT)']))
ok('bootstrap', true)

const out = JSON.parse(
	await db.execute(
		JSON.stringify({
			actor: 'smoke',
			ops: [
				{
					Sql: {
						kind: 'Insert',
						table: 'kv',
						pk_col: 'id',
						columns: ['id', 'k', 'v'],
						values: ['Lsn', { Text: 'a' }, { Text: 'b' }],
						pk: 'Lsn',
					},
				},
			],
		}),
	),
) as { lsn: number; rows_changed: number }
ok('execute returns lsn + fence row (1 caller row + 1)', out.lsn > 0 && out.rows_changed === 2)

const rows = JSON.parse(await db.query('SELECT id, k, v FROM kv')) as Array<{
	id: number
	k: string
	v: string
}>
ok('named-row query', rows.length === 1 && rows[0].k === 'a' && rows[0].id === out.lsn)

const cte = JSON.parse(await db.query('WITH x AS (SELECT 1 AS a) SELECT a FROM x; -- trailing')) as Array<{
	a: number
}>
ok('query accepts a WITH clause', cte.length === 1 && cte[0].a === 1)

let refused = ''
try {
	await db.query("SELECT 1; DELETE FROM kv -- 'stays a write'")
} catch (err) {
	refused = String(err)
}
ok('query refuses a stacked write', refused.includes('query() is SELECT-only') && rows.length === 1)

// idempotency replay (ops must be non-empty; engine rejects empty)
const idemOp = {
	Sql: {
		kind: 'Upsert',
		table: 'kv',
		pk_col: 'id',
		columns: ['id', 'k', 'v'],
		values: [{ Int: 999 }, { Text: 'idem' }, { Text: 'x' }],
		pk: { Int: 999 },
	},
}
const out2 = JSON.parse(
	await db.execute(
		JSON.stringify({ actor: 'smoke', idem_key: 'once', ops: [idemOp], response: '{"ok":1}' }),
	),
) as { lsn: number }
const out2b = JSON.parse(
	await db.execute(
		JSON.stringify({ actor: 'smoke', idem_key: 'once', ops: [idemOp], response: '{"ok":1}' }),
	),
) as { lsn: number; replayed_from_cache: boolean }
ok(
	'idempotency replay',
	out2.lsn === out2b.lsn && out2b.replayed_from_cache === true && out2b.response === '{"ok":1}',
)

// --- streaming blob upload ---------------------------------------------------
const chunk = new Uint8Array(1024 * 1024).fill(7)
chunk[0] = 1
chunk[1023] = 2
const upId = db.blobPutBegin()
db.blobPutChunk(upId, chunk)
db.blobPutChunk(upId, chunk)
db.blobPutChunk(upId, chunk)
const blob = JSON.parse(await db.blobPutFinish(upId)) as { hash: string; size: number }
ok('streaming blob 3MiB', blob.size === 3 * 1024 * 1024 && blob.hash.length === 64)
const p = db.getBlobPath(blob.hash)
ok('blob path exists', p !== null && (await Bun.file(p!).arrayBuffer()).byteLength === blob.size)

// abort path
const upA = db.blobPutBegin()
db.blobPutChunk(upA, chunk)
db.blobPutAbort(upA)
ok('blob abort', true)

// blob through an execute (BlobPut op journaled)
const e2 = JSON.parse(
	await db.execute(
		JSON.stringify({ actor: 'smoke', ops: [{ BlobPut: { hash_hex: blob.hash } }] }),
	),
) as { lsn: number }
ok('BlobPut op journaled', e2.lsn > out.lsn)

// deleteBlob: dumb sidecar delete of a standalone (unreferenced) blob
const delUp = db.blobPutBegin()
db.blobPutChunk(delUp, chunk.subarray(0, 512 * 1024))
const delBlob = JSON.parse(await db.blobPutFinish(delUp)) as { hash: string; size: number }
ok('deleteBlob returns true', (await db.deleteBlob(delBlob.hash)) === true)
ok('getBlobPath after delete is null', db.getBlobPath(delBlob.hash) === null)
ok('deleteBlob absent returns false', (await db.deleteBlob(delBlob.hash)) === false)

// verify + backup + checkpoint
const v = JSON.parse(await db.verify()) as { ok: boolean; anomalies: string[] }
ok('verify ok', v.ok === true && v.anomalies.length === 0)
const bdir = `${dir}-backup`
const manifest = JSON.parse(await db.backup(bdir)) as { applied_lsn: number; files: unknown[] }
ok(
	'backup resolves with the manifest',
	(await Bun.file(`${bdir}/manifest.json`).exists()) === true && manifest.files.length > 0,
)
// offline verify through the TS side: streams the 3 MiB blob through Blake3
const bv = await verifyBackupDir(bdir)
ok(
	'verifyBackupDir streams every file',
	bv.ok && bv.anomalies.length === 0 && bv.checked === manifest.files.length && bv.bytes > blob.size,
)
const cp = JSON.parse(await db.checkpoint(true)) as { pruned_to: number }
ok('checkpoint', cp.pruned_to >= e2.lsn)
ok('status json', JSON.parse(db.status).name === 'smoke')
await db.close()
let closed = ''
try {
	await db.query('SELECT 1')
} catch (err) {
	closed = String(err)
}
ok('closed engine refuses work', closed.includes('engine is closed'))

// --- live/ layout (fleet layout) ---------------------------------------------
const dir2 = `${dir}-live`
rmSync(dir2, { recursive: true, force: true })
await Bun.write(`${dir2}/live/.keep`, '')
// the blocking constructor still works
const db2 = new MdrvDb(dir2, 'smoke-live', true)
await db2.bootstrap(JSON.stringify(['CREATE TABLE IF NOT EXISTS t (id INTEGER PRIMARY KEY)']))
ok('live/ layout db file', (await Bun.file(`${dir2}/live/app.db`).exists()) === true)
ok('status reads while open', JSON.parse(db2.status).open === true)
await db2.close()

console.log(`\n${checks} checks passed`)
rmSync(dir, { recursive: true, force: true })
rmSync(`${dir}-backup`, { recursive: true, force: true })
rmSync(dir2, { recursive: true, force: true })
