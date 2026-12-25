import { afterEach, beforeEach, expect, test, vi } from 'vite-plus/test'

const createMapTileWorkers = vi.hoisted(() => vi.fn())
const MapLayer = vi.hoisted(() => ({ create: vi.fn() }))

vi.mock('@/api/backend', () => ({ getMapStyleUrlTemplate: vi.fn(async () => 'http://127.0.0.1:3210/styles/{style}') }))
vi.mock('@/features/wasm-widgets/utils/mapTileWorkers', () => ({ createMapTileWorkers }))
vi.mock('/wasm-bindings/wasm_map_bindings.js', () => ({ default: vi.fn(async () => {}), MapLayer }))

const VECTOR_SOURCE = { kind: 'vector' }
const SATELLITE_SOURCE = { kind: 'satellite', max_zoom: 19, tile_size: 256 }
/** Served style documents: each names its tiles under the source its kind reads. */
const STYLE_DOCUMENTS = {
  liberty: { sources: { openmaptiles: { tiles: ['http://127.0.0.1:3210/tiles/{z}/{x}/{y}.pbf'] } } },
  bright: { sources: { openmaptiles: { tiles: ['http://127.0.0.1:3210/tiles/{z}/{x}/{y}.pbf'] } } },
  satellite: { sources: { satellite: { tiles: ['http://127.0.0.1:3210/satellite/{z}/{x}/{y}'] } } },
}

let pendingTiles
let createMapLayers

beforeEach(async () => {
  vi.resetModules()
  createMapTileWorkers.mockReset().mockImplementation(() => ({ want: vi.fn(() => pendingTiles), dispose: vi.fn() }))
  MapLayer.create.mockReset().mockImplementation(async () => layer())
  pendingTiles = 0
  vi.spyOn(HTMLCanvasElement.prototype, 'getContext').mockReturnValue(null)
  vi.stubGlobal(
    'fetch',
    vi.fn(async (url) => {
      const document = STYLE_DOCUMENTS[url.split('/').at(-1)]
      return { ok: true, arrayBuffer: async () => new TextEncoder().encode(JSON.stringify(document)).buffer }
    }),
  )
  ;({ createMapLayers } = await import('@/features/wasm-widgets/utils/mapLayers'))
})
afterEach(() => {
  vi.unstubAllGlobals()
  vi.restoreAllMocks()
})

function layer() {
  return {
    missing: vi.fn(() => new Uint32Array()),
    draw: vi.fn(),
    draw_with_route: vi.fn(),
    set_route: vi.fn(),
    resize: vi.fn(),
    upload: vi.fn(),
    free: vi.fn(),
  }
}

function view(style, source, size = { width: 200, height: 100 }) {
  return JSON.stringify({
    renderer: {
      style,
      style_buildings: 'none',
      source,
      buildings: false,
      labels: false,
      paths: true,
      local_names: false,
      pixel_ratio: 1,
      msaa_samples: 4,
    },
    ...size,
    style_zoom: 15,
    opacity: 1,
    corner_radius_px: 0,
    camera: [0.5, 0.5, 15, 0, 0],
    labels: [],
    route: null,
  })
}

function setup() {
  const host = { schedule: vi.fn(), setReady: vi.fn() }
  const layers = createMapLayers(host)
  const holder = document.createElement('div')
  layers.attach('m', holder)
  return { ...host, layers, holder }
}

/** @param {number} count Renderers built so far. @returns {Promise<void>} Settles once that many have their workers. */
async function built(count) {
  await vi.waitFor(() => expect(createMapTileWorkers).toHaveBeenCalledTimes(count))
}

test('each tile source fetches from its own source in the served style', async () => {
  const { layers } = setup()
  layers.present('m', view('liberty', VECTOR_SOURCE), () => null)
  await built(1)
  layers.present('m', view('satellite', SATELLITE_SOURCE), () => null)
  await built(2)

  expect(createMapTileWorkers.mock.calls.map(([options]) => options.tileUrl)).toEqual([
    'http://127.0.0.1:3210/tiles/{z}/{x}/{y}.pbf',
    'http://127.0.0.1:3210/satellite/{z}/{x}/{y}',
  ])
  expect(JSON.parse(createMapTileWorkers.mock.calls[1][0].config).source).toEqual(SATELLITE_SOURCE)
})

test('another vector style keeps the shown canvas until its own tiles arrive', async () => {
  const { layers, holder, setReady } = setup()
  layers.present('m', view('liberty', VECTOR_SOURCE), () => null)
  await built(1)
  const libertyCanvas = holder.firstChild
  pendingTiles = 1
  layers.present('m', view('bright', VECTOR_SOURCE), () => null)
  await built(2)
  layers.present('m', view('bright', VECTOR_SOURCE), () => null)

  expect(holder.firstChild).toBe(libertyCanvas)
  expect(setReady).not.toHaveBeenCalledWith('m', false)
})

test('a satellite style takes the vector canvas down at once instead of keeping it under the new credit', async () => {
  const { layers, holder, setReady } = setup()
  layers.present('m', view('liberty', VECTOR_SOURCE), () => null)
  await built(1)
  const libertyLayer = await MapLayer.create.mock.results[0].value
  let resolveSatellite
  MapLayer.create.mockImplementationOnce(() => new Promise((resolve) => (resolveSatellite = resolve)))

  layers.present('m', view('satellite', SATELLITE_SOURCE), () => null)

  expect(holder.childElementCount).toBe(0)
  expect(libertyLayer.free).toHaveBeenCalledOnce()
  expect(createMapTileWorkers.mock.results[0].value.dispose).toHaveBeenCalledOnce()
  expect(setReady).toHaveBeenLastCalledWith('m', false)
  await vi.waitFor(() => expect(resolveSatellite).toBeDefined())
  resolveSatellite(layer())
  await built(2)
  expect(holder.childElementCount).toBe(1)
  expect(setReady).toHaveBeenLastCalledWith('m', true)
})

test('a stale build and a released renderer’s fatal error leave the wanted renderer alone', async () => {
  const { layers, holder, setReady } = setup()
  let resolveSatellite
  MapLayer.create.mockImplementationOnce(() => new Promise((resolve) => (resolveSatellite = resolve)))
  layers.present('m', view('satellite', SATELLITE_SOURCE), () => null)
  await vi.waitFor(() => expect(resolveSatellite).toBeDefined())
  layers.present('m', view('liberty', VECTOR_SOURCE), () => null)
  await built(1)
  const libertyCanvas = holder.firstChild

  const staleLayer = layer()
  resolveSatellite(staleLayer)
  await vi.waitFor(() => expect(staleLayer.free).toHaveBeenCalledOnce())
  expect(createMapTileWorkers).toHaveBeenCalledOnce()
  expect(holder.firstChild).toBe(libertyCanvas)

  layers.present('m', view('bright', VECTOR_SOURCE), () => null)
  await built(2)
  layers.present('m', view('bright', VECTOR_SOURCE), () => null)
  const brightCanvas = holder.firstChild
  expect(brightCanvas).not.toBe(libertyCanvas)
  vi.spyOn(console, 'warn').mockImplementation(() => {})
  createMapTileWorkers.mock.calls[0][0].onFatal(new Error('worker crashed'))
  expect(holder.firstChild).toBe(brightCanvas)
  expect(setReady).not.toHaveBeenCalledWith('m', false)
})

test('coming back to a failed satellite view retries it instead of leaving the vector canvas under its credit', async () => {
  vi.spyOn(console, 'warn').mockImplementation(() => {})
  const { layers, holder, setReady } = setup()
  MapLayer.create.mockRejectedValueOnce(new Error('satellite failed'))
  layers.present('m', view('satellite', SATELLITE_SOURCE), () => null)
  await vi.waitFor(() => expect(setReady).toHaveBeenLastCalledWith('m', false))
  // The same failed view isn't built again frame after frame.
  layers.present('m', view('satellite', SATELLITE_SOURCE), () => null)
  expect(MapLayer.create).toHaveBeenCalledOnce()

  layers.present('m', view('liberty', VECTOR_SOURCE), () => null)
  await built(1)
  expect(holder.childElementCount).toBe(1)
  let resolveSatellite
  MapLayer.create.mockImplementationOnce(() => new Promise((resolve) => (resolveSatellite = resolve)))
  layers.present('m', view('satellite', SATELLITE_SOURCE), () => null)

  expect(holder.childElementCount).toBe(0)
  expect(setReady).toHaveBeenLastCalledWith('m', false)
  await vi.waitFor(() => expect(resolveSatellite).toBeDefined())
  resolveSatellite(layer())
  await built(2)
  expect(createMapTileWorkers.mock.calls[1][0].tileUrl).toBe('http://127.0.0.1:3210/satellite/{z}/{x}/{y}')
  expect(setReady).toHaveBeenLastCalledWith('m', true)
})

test('a view past the satellite limits shows the placeholder on the same renderer until a smaller view fits', async () => {
  const { layers, holder, setReady, schedule } = setup()
  layers.present('m', view('satellite', SATELLITE_SOURCE), () => null)
  await built(1)
  const satelliteLayer = await MapLayer.create.mock.results[0].value
  const { want } = createMapTileWorkers.mock.results[0].value
  const canvas = holder.firstChild
  satelliteLayer.missing.mockReturnValue(undefined)
  want.mockClear()
  satelliteLayer.draw.mockClear()
  schedule.mockClear()

  layers.present('m', view('satellite', SATELLITE_SOURCE, { width: 4000, height: 3000 }), () => null)

  expect(want).not.toHaveBeenCalled()
  expect(satelliteLayer.draw).not.toHaveBeenCalled()
  expect(holder.style.visibility).toBe('hidden')
  expect(setReady).toHaveBeenLastCalledWith('m', false)
  expect(holder.firstChild).toBe(canvas)
  expect(satelliteLayer.free).not.toHaveBeenCalled()
  expect(schedule).toHaveBeenCalledOnce()

  schedule.mockClear()
  satelliteLayer.missing.mockReturnValue(new Uint32Array())
  layers.present('m', view('satellite', SATELLITE_SOURCE, { width: 300, height: 200 }), () => null)

  expect(want).toHaveBeenCalledWith(new Uint32Array())
  expect(schedule).toHaveBeenCalledOnce()
  expect(satelliteLayer.draw).toHaveBeenCalledOnce()
  expect(holder.style.visibility).toBe('')
  expect(setReady).toHaveBeenLastCalledWith('m', true)
  expect(holder.firstChild).toBe(canvas)
  expect(createMapTileWorkers).toHaveBeenCalledOnce()
  expect(MapLayer.create).toHaveBeenCalledOnce()
})

test('a replacement doesn’t fetch or show for a view past its limits', async () => {
  const { layers, holder } = setup()
  layers.present('m', view('satellite', SATELLITE_SOURCE), () => null)
  await built(1)
  const satelliteCanvas = holder.firstChild
  const aerialLayer = layer()
  aerialLayer.missing.mockReturnValue(undefined)
  MapLayer.create.mockResolvedValueOnce(aerialLayer)
  layers.present('m', view('satellite', { ...SATELLITE_SOURCE, max_zoom: 18 }), () => null)
  await built(2)
  const replacement = createMapTileWorkers.mock.results[1].value
  replacement.want.mockClear()

  layers.present('m', view('satellite', { ...SATELLITE_SOURCE, max_zoom: 18 }, { width: 4000, height: 3000 }), () => null)

  expect(replacement.want).not.toHaveBeenCalled()
  expect(holder.firstChild).toBe(satelliteCanvas)
})
