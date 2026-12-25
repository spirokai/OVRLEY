import { afterEach, beforeEach, expect, test, vi } from 'vite-plus/test'
import { createMapDownload } from '@/features/wasm-widgets/utils/mapDownload'
import { prepareMapTiles } from '@/api/backend'

vi.mock('@/api/backend', () => ({ prepareMapTiles: vi.fn() }))

const MAP = {
  map_style: 'liberty',
  show_labels: true,
  local_names: false,
  width: 400,
  height: 300,
  camera_mode: 'follow',
  orientation: 'rider_up',
  pitch: 45,
  follow_zoom: 16,
  fixed_zoom: 14,
  fixed_pan_x: 0,
  fixed_pan_y: 0,
  show_full_activity: false,
  line_color: '#ff0000',
}
const SCENE = { width: 1920, height: 1080 }

function snapshot(data) {
  return { widgets: [{ id: 'm', type: 'map', data }], scene: SCENE, rasterScale: 1, activityId: 'activity' }
}

beforeEach(() => {
  vi.resetAllMocks()
  vi.useFakeTimers()
  prepareMapTiles.mockResolvedValue(undefined)
})
afterEach(() => {
  vi.useRealTimers()
})

test('downloads again when the style changes the tile source', () => {
  const download = createMapDownload()
  download.update(snapshot(MAP))
  vi.runAllTimers()
  download.update(snapshot({ ...MAP, map_style: 'satellite' }))
  vi.runAllTimers()
  expect(prepareMapTiles.mock.calls.map((call) => call[1][0].map_style)).toEqual(['liberty', 'satellite'])
})

test('downloads again when labels change the tiles their placements see', () => {
  const download = createMapDownload()
  download.update(snapshot(MAP))
  vi.runAllTimers()
  download.update(snapshot({ ...MAP, show_labels: false }))
  vi.runAllTimers()
  expect(prepareMapTiles.mock.calls.map((call) => call[1][0].show_labels)).toEqual([true, false])
})

test('keeps the running download for edits that share its tiles', () => {
  const download = createMapDownload()
  download.update(snapshot(MAP))
  vi.runAllTimers()
  download.update(snapshot({ ...MAP, line_color: '#00ff00', local_names: true }))
  vi.runAllTimers()
  expect(prepareMapTiles).toHaveBeenCalledOnce()
})
