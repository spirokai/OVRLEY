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
const VECTOR = { kind: 'vector' }
const SATELLITE = { kind: 'satellite', max_zoom: 19, tile_size: 256 }
const STYLES = [
  { id: 'liberty', source: VECTOR },
  { id: 'bright', source: VECTOR },
  { id: 'satellite', source: SATELLITE },
  { id: 'aerial', source: SATELLITE },
]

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

/** @param {object[]} edits Map data, one update each. @returns {string[]} The style each download asked for. */
function downloads(edits) {
  const download = createMapDownload()
  for (const data of edits) {
    download.update(snapshot(data), STYLES)
    vi.runAllTimers()
  }
  return prepareMapTiles.mock.calls.map((call) => call[1][0].map_style)
}

test('downloads again when the style changes the tile source', () => {
  expect(downloads([MAP, { ...MAP, map_style: 'satellite' }, { ...MAP, map_style: 'bright' }])).toEqual(['liberty', 'satellite', 'bright'])
})

test('keeps the running download across styles that share a tile source', () => {
  expect(downloads([MAP, { ...MAP, map_style: 'bright' }])).toEqual(['liberty'])
  prepareMapTiles.mockClear()
  expect(
    downloads([
      { ...MAP, map_style: 'satellite' },
      { ...MAP, map_style: 'aerial' },
    ]),
  ).toEqual(['satellite'])
})

test('resolves a style that isn’t installed to the first installed one', () => {
  expect(downloads([{ ...MAP, map_style: 'uninstalled' }, MAP])).toEqual(['uninstalled'])
})

test('labels change the tiles only of a vector style', () => {
  expect(downloads([MAP, { ...MAP, show_labels: false }])).toEqual(['liberty', 'liberty'])
  prepareMapTiles.mockClear()
  expect(
    downloads([
      { ...MAP, map_style: 'satellite' },
      { ...MAP, map_style: 'satellite', show_labels: false },
    ]),
  ).toEqual(['satellite'])
})

test('keeps the running download for edits that share its tiles', () => {
  expect(downloads([MAP, { ...MAP, line_color: '#00ff00', local_names: true }])).toEqual(['liberty'])
})

test('downloads nothing until the installed styles are known', () => {
  const download = createMapDownload()
  download.update(snapshot(MAP), null)
  vi.runAllTimers()
  expect(prepareMapTiles).not.toHaveBeenCalled()
  download.update(snapshot(MAP), STYLES)
  vi.runAllTimers()
  expect(prepareMapTiles).toHaveBeenCalledOnce()
})

test('a resize settles before downloading, and removing the maps stops the download', () => {
  const download = createMapDownload()
  for (const width of [401, 402, 403]) download.update(snapshot({ ...MAP, width }), STYLES)
  vi.runAllTimers()
  expect(prepareMapTiles.mock.calls.map((call) => call[1][0].width)).toEqual([403])
  download.update({ ...snapshot(MAP), widgets: [] }, STYLES)
  expect(prepareMapTiles).toHaveBeenLastCalledWith('', [], SCENE, 1)
})
