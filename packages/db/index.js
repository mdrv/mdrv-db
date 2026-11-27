// @mdrv/db — native addon loader (ESM; see index.cjs for require())
import { createRequire } from 'node:module'
import { fileURLToPath } from 'node:url'

const { findAddon } = createRequire(import.meta.url)('./loader.cjs')
const addon = findAddon(fileURLToPath(new URL('.', import.meta.url)))

export const MdrvDb = addon.MdrvDb
export const blake3Hex = addon.blake3Hex
export const Blake3 = addon.Blake3
export default addon
