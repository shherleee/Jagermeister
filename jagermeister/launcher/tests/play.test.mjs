import assert from 'node:assert/strict'
import test from 'node:test'
import { runInNewContext } from 'node:vm'
import ts from 'typescript'
import { advancedEngineFields, graphicsTabFields, launchFields, postfxFields, upscalingTabFields, worldFields } from '../src/controls.ts'
import { ShaderStats } from '../src/shaderStats.ts'
import { launcherScript, modules, statements } from './launcher-source.mjs'

// Exercise the actual page logic, mocking only the host, storage and queues.
const names = ['getFieldDimState', 'runAction', 'upscalingPresetLabel', 'applyGraphicsPreset', 'applyConsolePreset', 'consolePresetValues', 'applyBestPreset', 'applyPreset', 'presetOverrides', 'upscalingPreset', 'graphicsPresets',
  'showFirstRun', 'requiredSetupFailure', 'firstRunReady', 'firstRunPlayHint', 'firstRunSubtitle',
  'matchesPreset', 'graphicsSnapshot', 'settingValue', 'formatChoiceLabel', 'beginPreparation', 'finishPreparation',
  'setPlayWhenDone', 'playWhenDone', 'preparationInputs', 'preparationPaths', 'shadersReady', 'isPlaying',
  'playHeading', 'statusText', 'updateTopbarLiveChip', 'updateActionbar', 'updateShaderDrawer', 'runtimeNote', 'dlssFgStackState',
  'requestPlayAfterFocus', 'renderFactsBarInner']
const variables = ['TITLE_CASE', 'CONSOLE_PRESET_KEYS', 'profiles', 'snapshotKey', 'snapshot', 'activeInputs', 'preparedInputs', 'launchAfter', 'focusAfterStart']
const parts = statements.filter(node =>
  (ts.isFunctionDeclaration(node) && names.includes(node.name?.text)) ||
  (ts.isVariableStatement(node) && variables.includes(node.declarationList.declarations[0].name.getText())))
assert.equal(parts.length, names.length + variables.length)
const script = launcherScript(parts.map(node => node.getText().replace(/^export /, '')).join('\n'))

function fixture(nvidia = true) {
  const elements = {}
  const writes = []
  const state = {
    advancedEngineFields, graphicsTabFields, postfxFields, upscalingTabFields, worldFields, elements, writes,
    ready: true, hardwarePending: false, values: { frame_rate: '40' }, pendingSettingWrites: {},
    config: { launch: { console: 'series-s', resolution: '1920x1080' }, paths: { cacheDir: 'cache' } },
    shaderStats: new ShaderStats(), telemetry: { startedAt: 1000 }, Date: { now: () => 11000 },
    setupChecks: [], selectedRuntimes: () => ({ pending: [], recommended: [] }),
    isNvidiaGpu: () => nvidia, compactGpuName: () => 'GPU', refreshSettingsViewPreservingFocus() {},
    el: id => elements[id], icons: { play: 'play', stop: 'stop' }, esc: String, tx: String,
    t: (key, ...values) => key.replace(/\{(\d+)\}/g, (_, index) => values[index]),
    pathsReady: () => true, getLanguage: () => 'en', formatDuration: ms => String(ms),
    saveConfig: async () => { writes.push('config') },
    flushSettingWrites() { writes.push({ ...state.pendingSettingWrites }); state.pendingSettingWrites = {} },
  }
  runInNewContext(script, state)
  return state
}

test('presets use one batch, preserve resolution and cap, and describe actual GPU choices', () => {
  for (const nvidia of [true, false]) {
    const s = fixture(nvidia)
    for (const [id, mode, draw, density] of [
      ['performance', 'performance', '80%', '65%'], ['balanced', 'quality', '100%', '100%'],
      ['quality', 'native', '125%', '100%'],
    ]) {
      s.applyGraphicsPreset(id)
      const [config, batch] = s.writes.splice(0)
      assert.equal(config, 'config')
      assert.equal(s.writes.length, 0)
      assert.equal(batch.frame_generation, '2x')
      assert.equal(batch.frame_generator, nvidia ? 'dlss' : 'fsr')
      assert.equal(batch.upscaler, batch.frame_generator)
      assert.equal(batch.upscaler_mode, mode)
      assert.equal(batch.draw_scale, draw)
      assert.equal(batch.crowd_density, density)
      assert.equal(batch.traffic_density, density)
      assert.equal(batch.reflex, nvidia ? 'on' : undefined)
      assert.equal(s.config.launch.useMfgUnlocker, nvidia ? true : undefined)
      assert.equal(s.config.launch.console, id === 'quality' ? 'series-x' : 'series-s')
      assert.equal(s.config.launch.resolution, '1920x1080')
      assert.equal(s.values.frame_rate, '40')
      const selected = s.graphicsPresets().find(s.matchesPreset)
      assert.equal(selected.id, id)
      assert.match(selected.description, nvidia ? /DLSS FG 2×/ : /FSR FG 2×/)
      assert.ok(selected.description.includes(draw) && selected.description.includes(density))
      assert.doesNotMatch(selected.description, /Gi?B/)
      if (!nvidia) assert.doesNotMatch(selected.description, /Reflex|DLAA|MFG/)
    }
  }
})

test('individual changes clear the preset and the Settings shortcut remains limited to upscaling', () => {
  const s = fixture()
  s.hardwarePending = true
  s.applyGraphicsPreset('quality')
  assert.deepEqual(s.writes, [])
  s.hardwarePending = false
  s.applyGraphicsPreset('balanced')
  for (const [target, key, value] of [[s.config.launch, 'resolution', 'default'], [s.config.launch, 'console', 'series-x'],
    [s.values, 'frame_rate', '60'], [s.values, 'upscaler', 'fsr'], [s.values, 'motion_blur', 'off'], [s.values, 'taa', '0']]) {
    const previous = target[key]
    target[key] = value
    assert.equal(s.graphicsPresets().find(s.matchesPreset), undefined, key)
    if (previous == null) delete target[key]
    else target[key] = previous
    assert.equal(s.graphicsPresets().find(s.matchesPreset).id, 'balanced')
  }
  s.applyBestPreset()
  assert.deepEqual(s.writes.at(-1), {
    upscaler: 'dlss', upscaler_mode: 'quality', frame_generator: 'dlss', frame_generation: '2x', reflex: 'on',
  })
})

test('Play when done is consumed once and only a successful current run establishes readiness', () => {
  const s = fixture()
  assert.equal(s.shadersReady(), false)
  assert.equal(s.playHeading()[0], 'Play')
  assert.match(s.renderFactsBarInner(), /Shaders · Not checked/)
  s.beginPreparation()
  s.setPlayWhenDone(true)
  s.process = { kind: 'shaders', active: false }
  s.shaderStats.ingest('prepared 5/5 shaders (3 cached, 2 newly translated, 3 pipelines, 0 skipped)')
  assert.equal(s.finishPreparation(), true)
  assert.equal(s.shadersReady(), true)
  assert.equal(s.playHeading()[0], 'Ready to play')
  assert.match(s.renderFactsBarInner(), /Shaders ready/)
  assert.equal(s.playWhenDone(), false)
  assert.equal(s.finishPreparation(), false)
  s.values.depth_of_field = 'off'
  assert.equal(s.shadersReady(), false)
})

test('cancelling, failure, compatibility, incomplete output and changed paths never auto-launch', () => {
  for (const change of [
    s => { s.process.cancelled = true }, s => { s.process.failed = true }, s => { s.stopping = true },
    s => { s.shaderStats.compatibility = true }, s => { s.shaderStats.ingest('PROGRESS 3/10') },
    s => { s.config.paths.cacheDir = 'changed' }, s => { s.config.paths.gameDir = 'changed' },
  ]) {
    const s = fixture()
    s.beginPreparation()
    s.setPlayWhenDone(true)
    s.process = { kind: 'shaders', active: false }
    change(s)
    assert.equal(s.finishPreparation(), false)
    assert.equal(s.playWhenDone(), false)
    assert.equal(s.shadersReady(), false)
  }
})

test('footer has no idle status, can cancel with missing data, and estimates remaining time off Play', () => {
  const s = fixture()
  assert.equal(s.statusText(), '')
  assert.equal(s.playHeading()[0], 'Play')
  s.firstRunPending = true
  assert.deepEqual([...s.playHeading()], ['Set up VODKA', 'VODKA finds most things on its own.'])
  assert.equal(s.statusText(), '')
  s.firstRunPending = false
  s.ready = false
  assert.equal(s.statusText(), 'Finish setup to play')
  s.process = { kind: 'shaders', active: true }
  for (const id of ['topbar-launch', 'launch-more', 'prepare-play', 'shader-progress', 'play-after-label', 'play-after', 'shader-pct', 'shader-eta']) {
    s.elements[id] = { classList: { toggle() {} } }
  }
  s.updateActionbar()
  assert.match(s.elements['topbar-launch'].innerHTML, /Cancel/)
  assert.equal(s.elements['topbar-launch'].disabled, false)
  assert.equal(s.elements['play-after'].disabled, true)
  assert.equal(s.elements['shader-eta'].textContent, 'Estimating…')
  s.shaderStats.ingest('PROGRESS 2/5')
  s.updateActionbar()
  assert.equal(s.elements['shader-pct'].textContent, '40%')
  assert.equal(s.elements['shader-eta'].textContent, 'About 15000 left')
  s.ready = true
  s.process = { kind: 'play', active: true }
  assert.equal(s.playHeading()[1], 'Changes here apply the next time you start the game. Press F10 in game to change settings now.')
  assert.equal(s.statusText(), 'Running · 10000')
  s.process = { kind: 'play', active: false, failed: true, crash: {} }
  assert.deepEqual([...s.playHeading()], ['The game closed unexpectedly', ''])
  s.process.crash = null
  assert.equal(s.playHeading()[0], 'Play')
})

test('first run keeps a secondary menu and keyboard preparation focuses the checkbox only once', () => {
  for (const moved of [false, true]) {
    const s = fixture()
    const doc = s.document = { body: {} }
    for (const id of ['topbar-launch', 'launch-more', 'prepare-play', 'shader-progress', 'play-after-label', 'play-after']) {
      s.elements[id] = { classList: { toggle(key, on) { this[key] = on } }, focus() { doc.activeElement = this } }
    }
    s.ready = false
    s.updateActionbar()
    assert.equal(s.elements['topbar-launch'].disabled, true)
    assert.equal(s.elements['launch-more'].disabled, false)
    assert.equal(s.elements['launch-more'].classList.primary, false)
    s.ready = true
    s.requestPlayAfterFocus()
    s.starting = true
    s.updateActionbar()
    s.setPlayWhenDone(true)
    s.starting = false
    s.updateActionbar()
    const before = doc.activeElement = moved ? {} : doc.body
    s.process = { active: true, kind: 'shaders' }
    s.updateActionbar()
    assert.equal(doc.activeElement, moved ? before : s.elements['play-after'])
    doc.activeElement = doc.body
    s.updateActionbar()
    assert.equal(doc.activeElement, doc.body)
  }
})

test('busy footer identifies the package and percentage regardless of prior failures', () => {
  const s = fixture()
  s.process = { active: false, failed: true }
  s.runtimeBusy = true
  s.packages = [{ id: 'fsr', title: 'AMD FidelityFX FSR' }]
  s.runtimeProgress = { id: 'fsr', message: 'Downloading', bytes: 6, total: 10 }
  assert.equal(s.statusText(), 'Installing · AMD FidelityFX FSR · 60%')
})

test('inline downloads require a known missing runtime and never offer DLSS on another GPU', () => {
  const s = fixture()
  assert.equal(s.runtimeNote('dlss'), '')
  s.runtimesChecked = true
  s.packages = [{ id: 'xess', status: 'Missing' }]
  s.values.frame_generator = 'dlss'
  assert.equal(s.runtimeNote('dlss'), '')
  s.values.frame_generation = '3x'
  assert.match(s.runtimeNote('dlss'), /data-action="install-dlss-fg"/)
  assert.match(s.runtimeNote('xess'), /data-runtime="xess"/)
  s.packages = ['streamline', 'mfg', 'dlss', 'xess'].map(id => ({ id, status: 'Verified' }))
  assert.equal(s.runtimeNote('dlss'), '')
  assert.equal(s.runtimeNote('xess'), '')
  s.isNvidiaGpu = () => false
  s.packages = [{ id: 'mfg', status: 'Missing' }]
  assert.equal(s.runtimeNote('dlss'), '')
})

test('Play and Settings install only missing components and preserve a custom graphics mix', async () => {
  for (const tab of ['Play', 'Settings']) {
    const s = fixture()
    s.tab = tab
    s.runtimesChecked = true
    s.packages = [{ id: 'dlss', status: 'Verified' }, { id: 'mfg', status: 'Installed' }, { id: 'streamline', status: 'Missing' }]
    s.config.launch.useMfgUnlocker = false
    Object.assign(s.values, {
      frame_generation: '3x', frame_generator: 'dlss', upscaler: 'fsr', upscaler_mode: 'performance', reflex: 'off',
    })
    const before = structuredClone([s.config, s.values])
    const installs = []
    s.installRuntimeIds = async ids => {
      installs.push(...ids)
      for (const pkg of s.packages) if (ids.includes(pkg.id)) pkg.status = 'Verified'
    }
    const note = s.runtimeNote('dlss')
    assert.match(note, /Until they're installed, the game uses FSR/)
    assert.equal(note.match(/data-action="install-dlss-fg"/g)?.length, 1)
    await s.runAction('install-dlss-fg', { dataset: {} })
    assert.deepEqual(installs, ['streamline', 'mfg'])
    assert.deepEqual([s.config, s.values], before)
    assert.deepEqual(s.writes, [])
    assert.equal(s.runtimeNote('dlss'), '')
    await s.runAction('apply-best-preset')
    assert.equal(s.config.launch.useMfgUnlocker, true)
    assert.equal(s.values.frame_generation, '2x')
    assert.equal(s.writes.length, 2)
  }
})

test('N05 presets describe, write and match the effective values with pinned frame generation', () => {
  for (const nvidia of [true, false]) {
    const s = fixture(nvidia)
    s.config.linux = { pins: { frame_generation: 'off' } }
    s.definitions = new Map([['frame_generation', { label: 'Frame generation' }]])
    const feedback = []
    const flush = s.flushSettingWrites
    s.flushSettingWrites = label => { feedback.push(label); flush() }
    s.applyBestPreset()
    s.applyGraphicsPreset('balanced')
    const selected = s.graphicsPresets().find(s.matchesPreset)
    assert.equal(selected.id, 'balanced')
    for (const text of [selected.description, ...feedback]) {
      assert.doesNotMatch(text, /2[×x]/)
      assert.match(text, /Unchanged by preset · Frame generation: Off/)
    }
    assert.equal(feedback.length, 2)
    for (const changes of s.writes.filter(write => typeof write === 'object')) {
      assert.equal('frame_generation' in changes, false)
      assert.equal(changes.upscaler, nvidia ? 'dlss' : 'fsr')
    }
    assert.equal(s.settingValue('frame_generation'), 'off')
    delete s.config.linux.pins.frame_generation
    s.applyBestPreset()
    assert.equal(s.settingValue('frame_generation'), '2x')
    assert.match(feedback.at(-1), /2×/)
  }
})

test('console presets normalize graphics keys, preserve resolution, upscaler_mode, and FPS caps, and set 720p and 10% density only for PS2', () => {
  const s = fixture()
  s.config.launch.resolution = '2560x1440'
  s.values.frame_rate = '60'
  s.values.desired_fps = '60'
  s.values.upscaler_mode = 'quality'
  s.values.crowd_density = '125%'
  s.values.traffic_density = '75%'

  const presetKeys = Object.keys(s.consolePresetValues('series-x'))
  assert.equal(presetKeys.includes('upscaler_mode'), false)
  assert.equal(presetKeys.includes('crowd_density'), false)
  assert.equal(presetKeys.includes('traffic_density'), false)
  assert.equal(presetKeys.length, 32)

  s.applyConsolePreset('ps5pro', 'series-x')
  assert.equal(s.values.global_illumination_quality, 'high')
  assert.equal(s.values.bvh_quality, 'ultra')
  assert.equal(s.values.rt_dynamic_shadows, 'on')
  assert.equal(s.values.rt_lod_light_shadows, 'on')
  assert.equal(s.values.texture_detail, 'full')
  assert.equal(s.config.launch.resolution, '2560x1440')
  assert.equal(s.values.frame_rate, '60')
  assert.equal(s.values.desired_fps, '60')
  assert.equal(s.values.upscaler_mode, 'quality')
  assert.equal('upscaler_mode' in s.writes.at(-1), false)
  assert.equal('frame_rate' in s.writes.at(-1), false)
  assert.equal('desired_fps' in s.writes.at(-1), false)
  assert.equal('crowd_density' in s.writes.at(-1), false)
  assert.equal('traffic_density' in s.writes.at(-1), false)
  assert.equal(s.values.crowd_density, '125%')
  assert.equal(s.values.traffic_density, '75%')

  s.applyConsolePreset('ps5', 'ps5pro')
  assert.equal(s.values.texture_detail, 'full')
  assert.equal(s.values.rt_dynamic_shadows, undefined)
  assert.equal(s.config.launch.resolution, '2560x1440')
  assert.equal(s.values.frame_rate, '60')
  assert.equal(s.values.desired_fps, '60')
  assert.equal(s.values.upscaler_mode, 'quality')
  assert.equal('upscaler_mode' in s.writes.at(-1), false)
  assert.equal('frame_rate' in s.writes.at(-1), false)
  assert.equal('desired_fps' in s.writes.at(-1), false)
  assert.equal('crowd_density' in s.writes.at(-1), false)
  assert.equal('traffic_density' in s.writes.at(-1), false)
  assert.equal(s.values.crowd_density, '125%')
  assert.equal(s.values.traffic_density, '75%')

  s.applyConsolePreset('series-s', 'ps5')
  assert.equal(s.config.launch.resolution, '2560x1440')
  assert.equal(s.values.frame_rate, '60')
  assert.equal(s.values.desired_fps, '60')
  assert.equal(s.values.upscaler_mode, 'quality')
  assert.equal('upscaler_mode' in s.writes.at(-1), false)
  assert.equal('frame_rate' in s.writes.at(-1), false)
  assert.equal('desired_fps' in s.writes.at(-1), false)
  assert.equal('crowd_density' in s.writes.at(-1), false)
  assert.equal('traffic_density' in s.writes.at(-1), false)
  assert.equal(s.values.crowd_density, '125%')
  assert.equal(s.values.traffic_density, '75%')

  s.applyConsolePreset('ps2', 'series-s')
  const expectedPs2 = {
    crowd_density: '10%',
    traffic_density: '10%',
    ray_reconstruction: 'off',
    neural_rendering: 'off',
    draw_scale: '50%',
    texture_detail: '2 levels down',
    global_illumination_quality: 'medium',
    bvh_quality: 'low',
    mirror_quality: 'low',
    rt_directional_shadows: 'low',
    rt_local_shadows: 'low',
    rt_lod_light_shadows: 'off',
    rt_dynamic_shadows: 'off',
    motion_blur: 'off',
    depth_of_field: 'off',
    lighting_quality: 'low',
    particle_quality: 'low',
    subsurface_scatter_quality: 'low',
    texture_quality: 'low',
    volumetrics_quality: 'low',
    water_quality: 'low',
    alpha_transmission: 'low',
    decal_quality: 'low',
    deepsurface_quality: 'low',
    pom_quality: 'low',
    shadow_soft_shadows: 'low',
    water_lighting_quality: 'low',
    water_simulation_quality: 'low',
    water_surface_wave_sim_quality: 'low',
    water_reflection_ssr: 'off',
    water_reflection_res_x: '256',
    water_reflection_res_y: '128',
    ped_max_texture_quality: 'low',
    ped_prop_max_texture_quality: 'low',
  }
  assert.equal(Object.keys(expectedPs2).length, 34)
  assert.equal(s.config.launch.resolution, '1280x720')
  assert.deepEqual(s.writes.at(-1), expectedPs2)
  for (const [key, value] of Object.entries(expectedPs2)) {
    assert.equal(s.values[key], value, key)
  }
  assert.equal(s.values.upscaler_mode, 'quality')
  assert.equal(s.values.frame_rate, '60')
  assert.equal(s.values.desired_fps, '60')

  const untestedKeys = [
    'lighting_quality', 'particle_quality', 'subsurface_scatter_quality', 'texture_quality',
    'volumetrics_quality', 'water_quality', 'alpha_transmission', 'decal_quality',
    'deepsurface_quality', 'pom_quality', 'shadow_soft_shadows', 'water_lighting_quality',
    'water_simulation_quality', 'water_surface_wave_sim_quality', 'water_reflection_ssr',
    'water_reflection_res_x', 'water_reflection_res_y', 'ped_max_texture_quality', 'ped_prop_max_texture_quality',
  ]
  for (const target of ['series-x', 'series-s', 'ps5', 'ps5pro']) {
    s.applyConsolePreset('ps2', target)
    assert.equal(s.values.water_reflection_res_x, '256')
    assert.equal(s.values.crowd_density, '10%')
    assert.equal(s.values.traffic_density, '10%')

    s.applyConsolePreset(target, 'ps2')
    const write = s.writes.at(-1)
    assert.equal(Object.keys(write).length, 32, target)
    assert.equal('upscaler_mode' in write, false, target)
    assert.equal('crowd_density' in write, false, target)
    assert.equal('traffic_density' in write, false, target)
    for (const key of untestedKeys) {
      assert.equal(write[key], 'default', `${target}:${key}`)
      assert.equal(s.values[key], undefined, `${target}:${key}`)
    }
    assert.equal(s.values.upscaler_mode, 'quality', target)
    assert.equal(s.values.crowd_density, '10%', target)
    assert.equal(s.values.traffic_density, '10%', target)
    if (target === 'ps5') assert.equal(s.values.texture_detail, 'full')
    if (target === 'ps5pro') assert.equal(s.values.global_illumination_quality, 'high')
  }

  s.values.crowd_density = '125%'
  s.values.traffic_density = '75%'
  s.config.launch.resolution = '3840x2160'
  for (const [next, prev] of [['ps5', 'series-x'], ['series-s', 'ps5'], ['series-x', 'series-s'], ['ps5pro', 'series-x']]) {
    s.applyConsolePreset(next, prev)
    assert.equal(s.config.launch.resolution, '3840x2160')
    assert.equal(s.values.crowd_density, '125%')
    assert.equal(s.values.traffic_density, '75%')
    assert.equal(s.values.upscaler_mode, 'quality')
  }

  s.applyConsolePreset('ps2', 'ps5pro')
  s.config.launch.console = 'ps2'
  assert.equal(s.config.launch.resolution, '1280x720')
  s.applyGraphicsPreset('balanced')
  assert.equal(s.config.launch.console, 'series-s')
  assert.equal(s.config.launch.resolution, '1280x720')
  assert.equal(s.values.frame_rate, '60')
  assert.equal(s.values.desired_fps, '60')
  for (const key of untestedKeys) {
    assert.equal(s.values[key], undefined, `graphicsPreset:${key}`)
  }
})

test('manual and F10 edits survive console re-clicks, launcher reload, hardware detection, and Play launch', async () => {
  const presetCallers = modules
    .filter(file => file.fileName !== 'graphics-presets.ts' && /\bapplyConsolePreset\s*\(/.test(file.text))
    .map(file => file.fileName)
  assert.deepEqual(presetCallers, ['pages/settings.ts'])

  const lifecycleNames = [
    'setLaunchOptionValue', 'applyConsolePreset', 'consolePresetValues', 'refreshSettings',
    'detectHardware', 'flushPendingWrites', 'launchProcess', 'isBusyProcess', 'setPlayWhenDone',
  ]
  const lifecycleParts = statements.filter(node =>
    (ts.isFunctionDeclaration(node) && lifecycleNames.includes(node.name?.text)) ||
    (ts.isVariableStatement(node) && node.declarationList.declarations[0].name.getText() === 'CONSOLE_PRESET_KEYS'))
  const lifecycleScript = launcherScript(lifecycleParts.map(node => node.getText().replace(/^export /, '')).join('\n'))

  const invocations = []
  const diskSettings = { upscaler_mode: 'balanced' }
  const state = {
    tab: 'Play',
    launchFields,
    ready: true,
    hardwarePending: true,
    starting: false,
    setupBusy: null,
    runtimeBusy: false,
    modsBusy: false,
    updateInstalling: false,
    updateRevision: 0,
    savingCount: 0,
    settingsRequest: 0,
    pendingSettingWrites: {},
    values: { ...diskSettings },
    pathStates: { gameDir: { state: 'ok' }, larpExe: { state: 'ok' }, dataDir: { state: 'ok' }, cacheDir: { state: 'ok' } },
    config: {
      launch: { console: 'series-s', resolution: '1920x1080' },
      paths: { gameDir: 'game', larpExe: 'vodka.exe', dataDir: 'data', cacheDir: 'cache' },
    },
    configQueue: Promise.resolve(),
    settingsQueue: Promise.resolve(),
    bindingsQueue: Promise.resolve(),
    window: { clearTimeout() {} },
    t: (key, ...values) => key.replace(/\{(\d+)\}/g, (_, index) => values[index]),
    launchChoiceLabel: String,
    formatChoiceLabel: String,
    pathsReady: () => true,
    requiredSetupFailure: () => false,
    refreshSettingsViewPreservingFocus() {},
    updateQuickGraphics() {},
    updateFactsBar() {},
    updateChrome() {},
    setNotice() {},
    el: () => null,
    getTopbarSubtitle: () => '',
    persistBindings() {},
    saveConfig: async () => { invocations.push(['save_config', structuredClone(state.config)]) },
    flushSettingWrites() {
      const batch = { ...state.pendingSettingWrites }
      state.pendingSettingWrites = {}
      if (Object.keys(batch).length) {
        invocations.push(['save_settings', batch])
        for (const [k, v] of Object.entries(batch)) {
          if (v === 'default') delete diskSettings[k]
          else diskSettings[k] = v
        }
      }
      return Promise.resolve()
    },
    invoke: async (cmd, args) => {
      invocations.push([cmd, structuredClone(args)])
      if (cmd === 'load_settings') return { ...diskSettings }
      if (cmd === 'hardware_info') return { vendorId: 0x10de, gpu: 'NVIDIA GeForce RTX 4070' }
      return undefined
    },
  }
  runInNewContext(lifecycleScript, state)

  // 1. Explicit click selects PS2.
  state.setLaunchOptionValue('console', 'ps2')
  assert.equal(state.config.launch.console, 'ps2')
  assert.equal(state.config.launch.resolution, '1280x720')
  assert.equal(state.values.upscaler_mode, 'balanced')
  assert.equal(state.values.water_reflection_res_x, '256')
  assert.equal(state.values.crowd_density, '10%')
  assert.equal(invocations.filter(([cmd]) => cmd === 'save_settings').length, 1)

  // 2. Manual launcher edits and F10 in-game edits override PS2 defaults.
  state.config.launch.resolution = '1920x1080'
  Object.assign(diskSettings, {
    water_quality: 'high',
    water_reflection_res_x: '1024',
    crowd_density: '65%',
    draw_scale: '90%',
    upscaler_mode: 'quality',
  })
  Object.assign(state.values, diskSettings)

  // 3. Re-clicking already selected PS2 does not re-apply the preset.
  invocations.length = 0
  state.setLaunchOptionValue('console', 'ps2')
  assert.equal(invocations.filter(([cmd]) => cmd === 'save_settings').length, 0)
  assert.equal(state.config.launch.resolution, '1920x1080')
  assert.equal(state.values.water_reflection_res_x, '1024')

  // 4. Launcher reload / refreshSettings + detectHardware preserve manual and F10 edits.
  invocations.length = 0
  await state.refreshSettings()
  await state.detectHardware()
  assert.equal(invocations.filter(([cmd]) => cmd === 'save_settings').length, 0)
  assert.equal(invocations.filter(([cmd]) => cmd === 'save_config').length, 0)
  assert.equal(state.config.launch.resolution, '1920x1080')
  assert.equal(state.values.water_quality, 'high')
  assert.equal(state.values.water_reflection_res_x, '1024')
  assert.equal(state.values.crowd_density, '65%')
  assert.equal(state.values.draw_scale, '90%')
  assert.equal(state.values.upscaler_mode, 'quality')

  // 5. Clicking Play launches with changes: {} and never writes settings.ini.
  invocations.length = 0
  await state.launchProcess('play')
  assert.equal(invocations.filter(([cmd]) => cmd === 'save_settings').length, 0)
  const startCall = invocations.find(([cmd]) => cmd === 'start_process')
  assert.ok(startCall)
  assert.equal(startCall[1].kind, 'play')
  assert.deepEqual(startCall[1].changes, {})
  assert.equal(startCall[1].config.launch.resolution, '1920x1080')
  assert.equal(state.values.water_reflection_res_x, '1024')
})
