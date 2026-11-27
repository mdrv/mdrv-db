// @mdrv/db — native addon loader (CommonJS; see index.js for ESM)
// Throws when the addon is missing or cannot load on this platform: a
// consumer must not get an empty module and fail later, far from the cause.
module.exports = require('./loader.cjs').findAddon(__dirname)
