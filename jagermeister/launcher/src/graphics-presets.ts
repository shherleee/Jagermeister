import { advancedEngineFields, graphicsTabFields, postfxFields, upscalingTabFields, worldFields } from './controls'
import { t } from './i18n'
import { flushSettingWrites, saveConfig } from './persistence'
import { formatChoiceLabel, isNvidiaGpu, settingValue } from './render'
import { state } from './state'
import { type LaunchOptions, type Values } from './types'
import { views } from './views'

type GraphicsPreset = {
  launch: Partial<LaunchOptions>
  settings: Values
}

const profiles = [
  { id: 'performance', label: 'Performance', console: 'series-s', mode: 'performance', texture: '1 level down', draw: '80%', density: '65%', blur: 'off' },
  { id: 'balanced', label: 'Balanced', console: 'series-s', mode: 'quality', texture: 'full', draw: '100%', density: '100%', blur: 'default' },
  { id: 'quality', label: 'Quality', console: 'series-x', mode: 'native', texture: 'full', draw: '125%', density: '100%', blur: 'default' },
]

function presetOverrides(): [string, string][] {
  const pins = state.config.linux?.pins
  if (!pins) return []
  return (['upscaler', 'upscaler_mode', 'frame_generation'] as const)
    .flatMap(key => pins[key] ? [[key, pins[key]]] : [])
}

function upscalingPreset(nvidia: boolean, mode: string): GraphicsPreset {
  const provider = nvidia ? 'dlss' : 'fsr'
  const settings: Values = {
    upscaler: provider, upscaler_mode: mode, frame_generator: provider, frame_generation: '2x',
  }
  // Compute the writable subset once. Matching, preview and apply must agree.
  for (const [key] of presetOverrides()) delete settings[key]
  if (nvidia) settings.reflex = 'on'
  return { launch: nvidia ? { useMfgUnlocker: true } : {}, settings }
}

function graphicsPresets() {
  const nvidia = isNvidiaGpu()
  return profiles.map(profile => {
    const { launch, settings } = upscalingPreset(nvidia, profile.mode)
    launch.console = profile.console
    Object.assign(settings, {
      texture_detail: profile.texture, draw_scale: profile.draw, crowd_density: profile.density,
      traffic_density: profile.density, motion_blur: profile.blur, depth_of_field: profile.blur,
    })
    const mode = profile.mode === 'native' && !nvidia ? t('Native') : formatChoiceLabel(profile.mode)
    const description = [
      profile.console === 'series-s' ? 'Series S' : 'Series X',
      ...(presetOverrides().length
        ? [upscalingPresetLabel(nvidia, profile.mode)]
        : [t('{0} {1} + {0} FG 2×', nvidia ? 'DLSS' : 'FSR', mode), ...(nvidia ? [t('Reflex and MFG-Unlocker on')] : [])]),
      t('Textures {0}', formatChoiceLabel(profile.texture)),
      t('Draw distance {0}', profile.draw), t('Crowds and traffic {0}', profile.density),
      t('Motion blur and depth of field {0}', formatChoiceLabel(profile.blur)),
    ].join(' · ')
    return { id: profile.id, label: profile.label, description, launch, settings }
  })
}

// Preserve the player's output size, FPS cap and other independent choices.
// Track them alongside the preset so changing any graphics row also clears it.
function graphicsSnapshot(): string {
  return JSON.stringify([...graphicsTabFields, ...postfxFields, ...upscalingTabFields, ...worldFields, ...advancedEngineFields]
    .map(key => key in state.config.launch ? state.config.launch[key as keyof LaunchOptions] : settingValue(key)))
}

const snapshotKey = 'vodka.graphicsPreset'
let snapshot: string | null = null
function matchesPreset({ launch, settings }: GraphicsPreset): boolean {
  if (state.hardwarePending) return false
  if (!snapshot) {
    try { snapshot = localStorage.getItem(snapshotKey) } catch { /* session only */ }
  }
  return (!snapshot || snapshot === graphicsSnapshot()) &&
    Object.entries(launch).every(([key, value]) => state.config.launch[key as keyof LaunchOptions] === value) &&
    Object.entries(settings).every(([key, value]) => settingValue(key) === value)
}

function applyPreset({ launch, settings }: GraphicsPreset, label: string): void {
  if (Object.keys(launch).length) {
    Object.assign(state.config.launch, launch)
    void saveConfig().catch(() => undefined) // saveConfig reports the error.
  }
  for (const [key, value] of Object.entries(settings)) {
    state.pendingSettingWrites[key] = value
    if (value === 'default') delete state.values[key]
    else state.values[key] = value
  }
  void flushSettingWrites(label)
}

const CONSOLE_PRESET_KEYS = [
  'global_illumination_quality',
  'bvh_quality',
  'mirror_quality',
  'rt_directional_shadows',
  'rt_local_shadows',
  'rt_lod_light_shadows',
  'rt_dynamic_shadows',
  'texture_detail',
  'draw_scale',
  'ray_reconstruction',
  'neural_rendering',
  'motion_blur',
  'depth_of_field',
  'lighting_quality',
  'particle_quality',
  'subsurface_scatter_quality',
  'texture_quality',
  'volumetrics_quality',
  'water_quality',
  'alpha_transmission',
  'decal_quality',
  'deepsurface_quality',
  'pom_quality',
  'shadow_soft_shadows',
  'water_lighting_quality',
  'water_simulation_quality',
  'water_surface_wave_sim_quality',
  'water_reflection_ssr',
  'water_reflection_res_x',
  'water_reflection_res_y',
  'ped_max_texture_quality',
  'ped_prop_max_texture_quality',
] as const

function consolePresetValues(profile: string): Values {
  const values: Values = {}
  for (const key of CONSOLE_PRESET_KEYS) values[key] = 'default'
  if (profile === 'ps2') {
    Object.assign(values, {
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
    })
  } else if (profile === 'ps5') {
    values.texture_detail = 'full'
  } else if (profile === 'ps5pro') {
    Object.assign(values, {
      texture_detail: 'full',
      rt_directional_shadows: 'low',
      rt_local_shadows: 'low',
      bvh_quality: 'ultra',
      rt_dynamic_shadows: 'on',
      rt_lod_light_shadows: 'on',
      global_illumination_quality: 'high',
    })
  }
  return values
}

function applyGraphicsPreset(id: string): void {
  const preset = graphicsPresets().find(item => item.id === id)
  if (!preset || state.hardwarePending) return
  const settings = { ...preset.settings }
  const currentConsole = state.config.launch.console
  if ((currentConsole === 'ps5pro' || currentConsole === 'ps2') && preset.launch.console !== currentConsole) {
    for (const key of CONSOLE_PRESET_KEYS) {
      if (!(key in settings)) settings[key] = 'default'
    }
  }
  applyPreset({ ...preset, settings }, presetOverrides().length ? preset.description : t(preset.label))
  snapshot = graphicsSnapshot()
  try { localStorage.setItem(snapshotKey, snapshot) } catch { /* session only */ }
  views.refreshSettingsViewPreservingFocus()
}

function applyConsolePreset(next: string, _previous: string): void {
  if (next === 'ps2') {
    state.config.launch.resolution = '1280x720'
  }
  const changes = consolePresetValues(next)
  const pins = state.config.linux?.pins
  for (const [key, value] of Object.entries(changes)) {
    if (pins && key in pins) continue
    state.pendingSettingWrites[key] = value
    if (value === 'default') delete state.values[key]
    else state.values[key] = value
  }
  const label = next === 'ps2' ? 'PS2'
    : next === 'ps5pro' ? 'PS5 Pro'
    : next === 'ps5' ? 'PlayStation 5'
    : next === 'series-s' ? 'Series S'
    : next === 'series-x' ? 'Series X'
    : undefined
  void flushSettingWrites(label)
}

function upscalingPresetLabel(nvidia: boolean, mode = 'quality'): string {
  const overrides = presetOverrides()
  if (overrides.length) {
    const { settings } = upscalingPreset(nvidia, mode)
    const applied = ['upscaler', 'upscaler_mode', 'frame_generator', 'frame_generation']
      .filter(key => key in settings)
      .map(key => t('{0}: {1}', t(state.definitions.get(key)?.label ?? key), formatChoiceLabel(settings[key])))
    if (nvidia) applied.push(t('Reflex and MFG-Unlocker on'))
    const excluded = overrides.map(([key, value]) =>
      t('{0}: {1}', t(state.definitions.get(key)?.label ?? key), formatChoiceLabel(value)))
    return [...applied, t('Unchanged by preset · {0}', excluded.join(', '))].join(' · ')
  }
  return nvidia ? t('DLSS Quality + DLSS FG 2× + Reflex + MFG-Unlocker') : t('FSR Quality + FSR FG 2×')
}

// The Settings shortcut changes only upscaling and frame generation.
function applyBestPreset(): void {
  if (state.hardwarePending) return
  const nvidia = isNvidiaGpu()
  applyPreset(upscalingPreset(nvidia, 'quality'), upscalingPresetLabel(nvidia))
  views.refreshSettingsViewPreservingFocus()
}

export { applyBestPreset, applyConsolePreset, applyGraphicsPreset, graphicsPresets, matchesPreset, presetOverrides, upscalingPresetLabel }
