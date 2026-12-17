import assert from 'node:assert/strict'
import test from 'node:test'
import { runInNewContext } from 'node:vm'
import ts from 'typescript'
import { launcherScript, statements } from './launcher-source.mjs'

const names = ['recommendedVramGovernorPct', 'recommendedDriverCacheTrim', 'recommendedPreset', 'applySetupFix']
const handlers = statements.filter(node => ts.isFunctionDeclaration(node) && names.includes(node.name?.text))
assert.equal(handlers.length, names.length)

const script = launcherScript(handlers.map(node => node.getText().replace(/^export /, '')).join('\n'))
const GIB = 1024 ** 3

function fixture(vramBytes, pct = 80, manual = false, totalRamBytes = undefined, trim = false, trimManual = false) {
  const saves = []
  const state = {
    hardware: vramBytes == null && totalRamBytes == null ? undefined : { vramBytes, totalRamBytes },
    config: { launch: { console: 'series-x', vramGovernorPct: pct, driverCacheTrim: trim } },
    vramGovernorManual: manual,
    driverCacheTrimManual: trimManual,
    setupBusy: null,
    setupResults: {},
    tab: 'System',
    saves,
    t: text => text,
    settingValue: () => 'default',
    saveTitleSetting() {},
    async flushSettingWrites() {},
    async saveConfig(label) { saves.push(label) },
    renderPane() {},
    updateChrome() {},
    async invoke() {},
  }
  runInNewContext(script, state)
  return state
}

test('recommendedVramGovernorPct maps 8, 12, and 16+ GiB GPU classes to 80, 85, and 90%', () => {
  const s = fixture(null)
  assert.equal(s.recommendedVramGovernorPct(undefined), 80)
  assert.equal(s.recommendedVramGovernorPct(0), 80)
  assert.equal(s.recommendedVramGovernorPct(8 * GIB), 80)
  assert.equal(s.recommendedVramGovernorPct(9.5 * GIB - 1), 80)

  assert.equal(s.recommendedVramGovernorPct(9.5 * GIB), 85)
  assert.equal(s.recommendedVramGovernorPct(12 * GIB), 85)
  assert.equal(s.recommendedVramGovernorPct(13.5 * GIB - 1), 85)

  assert.equal(s.recommendedVramGovernorPct(13.5 * GIB), 90)
  assert.equal(s.recommendedVramGovernorPct(16 * GIB), 90)
  assert.equal(s.recommendedVramGovernorPct(24 * GIB), 90)
})

test('preset auto-setup updates vramGovernorPct unless user changed slider manually', async () => {
  const auto12 = fixture(12 * GIB, 80, false)
  assert.equal(await auto12.applySetupFix('preset'), true)
  assert.equal(auto12.config.launch.vramGovernorPct, 85)
  assert.deepEqual(auto12.saves, ['Recommended settings'])

  const manual12 = fixture(12 * GIB, 77, true)
  assert.equal(await manual12.applySetupFix('preset'), true)
  assert.equal(manual12.config.launch.vramGovernorPct, 77)
  assert.deepEqual(manual12.saves, [])
})

test('recommendedDriverCacheTrim enables only on <= 18 GiB RAM and respects manual choice', async () => {
  const s = fixture(null)
  assert.equal(s.recommendedDriverCacheTrim(undefined), false)
  assert.equal(s.recommendedDriverCacheTrim(0), false)
  assert.equal(s.recommendedDriverCacheTrim(16 * GIB), true)
  assert.equal(s.recommendedDriverCacheTrim(18 * GIB), true)
  assert.equal(s.recommendedDriverCacheTrim(18 * GIB + 1), false)
  assert.equal(s.recommendedDriverCacheTrim(32 * GIB), false)

  const auto16 = fixture(null, 80, false, 16 * GIB, false, false)
  assert.equal(await auto16.applySetupFix('preset'), true)
  assert.equal(auto16.config.launch.driverCacheTrim, true)
  assert.deepEqual(auto16.saves, ['Recommended settings'])

  const manual16 = fixture(null, 80, false, 16 * GIB, false, true)
  assert.equal(await manual16.applySetupFix('preset'), true)
  assert.equal(manual16.config.launch.driverCacheTrim, false)
  assert.deepEqual(manual16.saves, [])
})
