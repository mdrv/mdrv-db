// @mdrv/db — native addon loader, shared by index.js (ESM) and index.cjs.
const path = require('node:path')
const fs = require('node:fs')

// Linux without a glibc runtime version is musl (Alpine). Platform and arch
// look the same, but the GNU build of the addon cannot load there; without
// this check the user sees a linker error from inside the .node file.
function unsupportedReason() {
	if (process.platform !== 'linux') return null
	let header
	try {
		header = process.report?.getReport?.().header
	} catch {
		return null // no report here: let the load try
	}
	if (header && !header.glibcVersionRuntime) {
		return (
			'musl Linux is not supported by the npm addon (it is built against glibc). ' +
			'Use the static mdrv-db CLI there, or a glibc base image.'
		)
	}
	return null
}

function findAddon(dir) {
	const platform = `${process.platform}-${process.arch}`
	const reason = unsupportedReason()
	if (reason) {
		throw new Error(`@mdrv/db: ${reason}`)
	}
	for (const name of [
		`mdrv-db.${platform}-gnu.node`,
		`mdrv-db.${platform}.node`,
		'libmdrv_db.so',
	]) {
		const p = path.join(dir, name)
		if (fs.existsSync(p)) {
			return require(p)
		}
	}
	throw new Error(
		`@mdrv/db: no native addon found for ${platform}. The package ships prebuilt addons for ` +
			'linux x64/arm64 (glibc), darwin x64/arm64 and win32 x64; nothing is built from source.',
	)
}

module.exports = { findAddon }
