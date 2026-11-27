/**
 * @mdrv/db-config — typed fleet config (loadConfig over smol-toml).
 * The static config lives in ~/.config/mdrv-db/config.toml; only the
 * mdrv-db CLI and daemon read it (apps never do). MdrvDbHooks types the
 * optional per-app event hooks; the daemon never executes scripts.
 */
import { parse } from 'smol-toml'

/**
 * Display label for `mdrv-db config`, nothing more. The engine's fsync
 * setting is the owning app's call (`fsyncEachWrite` on the `MdrvDb`
 * constructor); nothing routes this value into an engine.
 */
export type Durability = 'per-write'

export interface BackupPolicy {
	cron: string
	/** Age-based prune. Union with `keep`: either rule retires, newest always kept */
	retention_days?: number
	/** Count-based cap (newest backup always exempt) */
	keep?: number
	/** Disk-guard floor on the backup volume, e.g. "10G" (default "1G", "0" = off) */
	min_free?: string
	/** Legacy; not read by the daemon */
	mode?: 'online-or-offline' | 'online' | 'offline'
}

/** Circle membership = AND of label predicates. */
export interface CircleConfig {
	labels: Array<[string, string]>
	observers: string[]
}

export interface RpcConfig {
	/** Owner app's admin RPC endpoint, e.g. http://127.0.0.1:8100/mdrv/rpc */
	url: string
	/** Env var holding the shared token (read by both owner and daemon) */
	token_env: string
}

export interface DbConfig {
	name?: string
	owner: string
	/** Absolute data dir override; default <sched.data_root>/<slug> */
	data_dir?: string
	/** Maintenance RPC on the owner app; absent = offline-only */
	rpc?: RpcConfig
	/** Console display label (PATCH /api/slugs/{slug}/meta or config --set) */
	title?: string
	/** Console, free-form */
	description?: string
	/** Console filter chips */
	labels?: string[]
	/** Console display rank, ascending (PATCH /api/fleet/order rewrites densely) */
	order?: number
	/** Display label (see `Durability`); not an engine setting */
	durability?: Durability
	backup?: BackupPolicy
	/** Legacy cadence; not read by the daemon (a backup job verifies its own backup) */
	verify?: 'weekly' | 'daily' | 'off'
	/** Legacy app-domain table; not read by the CLI or daemon (convention only) */
	mid?: {
		admins?: string[]
		session?: { access_ttl_min?: number; refresh_ttl_days?: number; max_per_user?: number }
		mid?: {
			min_len?: number
			max_len?: number
			rename_cooldown_days?: number
			renames_per_period?: number
			period_days?: number
			squat_days?: number
		}
		privacy?: { ip?: 'prefix' | 'none' }
		outbox?: { retention_days?: number }
		circle?: Record<string, CircleConfig>
	}
	[key: string]: unknown
}

export interface MdrvDbConfig {
	/** Reserved: read by nothing today, typed so existing files still parse */
	defaults?: { durability?: Durability; verify?: string }
	sched?: { data_root?: string }
	db: Record<string, DbConfig>
}

export interface MdrvDbEvent {
	seq: number
	type: string
	member_id: string
	payload: Record<string, unknown>
	created_at: number
}

export interface MdrvDbHooks {
	onEvent?: (evt: MdrvDbEvent, mdrv: unknown) => void | Promise<void>
}

export function loadConfig(text: string): MdrvDbConfig {
	return parse(text) as unknown as MdrvDbConfig
}
