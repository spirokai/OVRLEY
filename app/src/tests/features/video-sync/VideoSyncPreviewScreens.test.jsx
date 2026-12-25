import { act, render, screen, waitFor } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { beforeAll, beforeEach, describe, expect, test, vi } from 'vite-plus/test'

const getMapStyleUrlTemplate = vi.hoisted(() => vi.fn())
const listMapStyles = vi.hoisted(() => vi.fn())
// A satellite style comes first, so the MapLibre picker's own first style is the first vector one.
const INSTALLED_STYLES = [
  {
    id: 'satellite',
    label: 'Satellite',
    background: [0, 0, 0],
    source: { kind: 'satellite', max_zoom: 19, tile_size: 256 },
    attribution: 'Imagery provider',
  },
  ...['liberty', 'bright', 'dark', 'fiord', 'positron'].map((id) => ({
    id,
    label: id.charAt(0).toUpperCase() + id.slice(1),
    background: [0, 0, 0],
    source: { kind: 'vector' },
    attribution: 'OpenFreeMap © OpenMapTiles © OpenStreetMap',
  })),
]
const attachSpeedCanvas = vi.hoisted(() => vi.fn())
const useWasmWidgets = vi.hoisted(() => vi.fn())
const mapOptions = vi.hoisted(() => vi.fn())
const markerOptions = vi.hoisted(() => vi.fn())
const eventHandlers = vi.hoisted(() => new Map())
const markerEventHandlers = vi.hoisted(() => new Map())
const source = vi.hoisted(() => ({ setData: vi.fn() }))
const navigationSource = vi.hoisted(() => ({ setData: vi.fn() }))
const getPreference = vi.hoisted(() => vi.fn())
const setPreference = vi.hoisted(() => vi.fn())
const resizeObserver = vi.hoisted(() => ({ callbacks: [] }))
const canvasContainer = vi.hoisted(() => ({ style: { cursor: '' } }))
const map = vi.hoisted(() => {
  let hasCourseSource = false
  return {
    addControl: vi.fn(),
    addLayer: vi.fn(),
    addSource: vi.fn(() => {
      hasCourseSource = true
    }),
    fitBounds: vi.fn(),
    getCanvasContainer: vi.fn(() => canvasContainer),
    getSource: vi.fn(() => (hasCourseSource ? source : null)),
    off: vi.fn((name) => eventHandlers.delete(name)),
    on: vi.fn((name, handler) => eventHandlers.set(name, handler)),
    project: vi.fn((position) => ({ x: (position.lng ?? position[0]) * 10, y: (position.lat ?? position[1]) * 10 })),
    remove: vi.fn(),
    resize: vi.fn(),
    setStyle: vi.fn(() => {
      hasCourseSource = false
    }),
    unproject: vi.fn((point) => ({ lng: point.x / 10, lat: point.y / 10 })),
    reset() {
      hasCourseSource = false
    },
  }
})
const navigationEventHandlers = vi.hoisted(() => new Map())
const navigationMap = vi.hoisted(() => {
  let hasCourseSource = false
  return {
    addControl: vi.fn(),
    addLayer: vi.fn(),
    addSource: vi.fn(() => {
      hasCourseSource = true
    }),
    getContainer: vi.fn(() => ({ clientHeight: 320 })),
    getSource: vi.fn(() => (hasCourseSource ? navigationSource : null)),
    isZooming: vi.fn(() => false),
    jumpTo: vi.fn(),
    on: vi.fn((name, handler) => navigationEventHandlers.set(name, handler)),
    remove: vi.fn(),
    resize: vi.fn(),
    setStyle: vi.fn(() => {
      hasCourseSource = false
    }),
    setTransformCameraUpdate: vi.fn(),
    scrollZoom: { enable: vi.fn() },
    touchZoomRotate: { disableRotation: vi.fn() },
    reset() {
      hasCourseSource = false
    },
  }
})
const markerElement = vi.hoisted(() => ({ addEventListener: vi.fn(), removeEventListener: vi.fn() }))
const marker = vi.hoisted(() => ({ addTo: vi.fn(), getElement: vi.fn(), remove: vi.fn(), setLngLat: vi.fn() }))
const playbackMarker = vi.hoisted(() => ({ addTo: vi.fn(), remove: vi.fn(), setLngLat: vi.fn() }))
const navigationMarker = vi.hoisted(() => ({ addTo: vi.fn(), getElement: vi.fn(), remove: vi.fn(), setLngLat: vi.fn() }))
const popup = vi.hoisted(() => ({ getElement: vi.fn(), on: vi.fn(), setDOMContent: vi.fn() }))
const popupContent = vi.hoisted(() => ({ addEventListener: vi.fn(), click: vi.fn() }))

vi.mock('@/api/backend', () => ({ getMapStyleUrlTemplate, listMapStyles }))
vi.mock('@/lib/preferences-store', () => ({ getPreference, setPreference }))
vi.mock('@/features/wasm-widgets/hooks/useWasmWidgets', () => ({ useWasmWidgets }))

vi.mock('maplibre-gl', () => ({
  LngLat: class {
    static convert([lng, lat]) {
      return { lng, lat }
    }
  },
  LngLatBounds: class {
    extend() {
      return this
    }
  },
  Map: vi.fn(function Map(options) {
    mapOptions(options)
    return options.dragPan === false ? navigationMap : map
  }),
  Marker: vi.fn(function Marker(options) {
    markerOptions(options)
    if (options?.element?.className.includes('video-sync-navigation-marker')) {
      navigationMarker.setLngLat.mockReturnValue(navigationMarker)
      navigationMarker.addTo.mockReturnValue(navigationMarker)
      navigationMarker.getElement.mockReturnValue(options.element)
      return navigationMarker
    }
    const markerInstance = options?.element?.className.includes('bg-[#EF6C15]') ? playbackMarker : marker
    markerInstance.setLngLat.mockReturnValue(markerInstance)
    markerInstance.addTo.mockReturnValue(markerInstance)
    if (markerInstance === playbackMarker) return markerInstance

    marker.setPopup.mockReturnValue(marker)
    marker.on.mockImplementation((name, handler) => markerEventHandlers.set(name, handler))
    marker.off.mockImplementation((name) => markerEventHandlers.delete(name))
    marker.getLngLat.mockReturnValue({ lng: 8.535, lat: 47.375 })
    marker.getElement.mockReturnValue(markerElement)
    return marker
  }),
  Popup: vi.fn(function Popup() {
    popup.setDOMContent.mockImplementation((content) => {
      popupContent.content = content
      return popup
    })
    return popup
  }),
  NavigationControl: vi.fn(function NavigationControl() {}),
}))

vi.mock('@/features/video-preview', () => ({
  VideoPreviewSurface: ({ children }) => <div data-testid="video-preview-surface">{children}</div>,
}))

import VideoSyncPreviewScreens from '@/features/video-sync/components/VideoSyncPreviewScreens'

describe('VideoSyncPreviewScreens', () => {
  beforeAll(() => {
    globalThis.ResizeObserver = class ResizeObserver {
      constructor(callback) {
        this.callback = callback
      }
      observe() {
        resizeObserver.callbacks.push(this.callback)
      }
      unobserve() {}
      disconnect() {}
    }
    HTMLElement.prototype.hasPointerCapture = vi.fn(() => false)
    HTMLElement.prototype.setPointerCapture = vi.fn()
    HTMLElement.prototype.releasePointerCapture = vi.fn()
    HTMLElement.prototype.scrollIntoView = vi.fn()
  })

  beforeEach(() => {
    getMapStyleUrlTemplate.mockReset()
    getMapStyleUrlTemplate.mockResolvedValue('http://127.0.0.1:3210/styles/{style}')
    listMapStyles.mockReset()
    listMapStyles.mockResolvedValue(INSTALLED_STYLES)
    attachSpeedCanvas.mockReset()
    useWasmWidgets.mockReset().mockReturnValue({ attach: attachSpeedCanvas, error: null })
    getPreference.mockReset()
    getPreference.mockResolvedValue(undefined)
    setPreference.mockReset()
    setPreference.mockResolvedValue(undefined)
    resizeObserver.callbacks = []
    canvasContainer.style.cursor = ''
    mapOptions.mockClear()
    markerOptions.mockClear()
    eventHandlers.clear()
    markerEventHandlers.clear()
    source.setData.mockClear()
    navigationSource.setData.mockClear()
    marker.addTo.mockClear()
    marker.remove.mockClear()
    marker.setLngLat.mockClear()
    marker.setPopup = vi.fn()
    marker.on = vi.fn()
    marker.off = vi.fn()
    marker.getLngLat = vi.fn()
    marker.getElement = vi.fn(() => markerElement)
    playbackMarker.addTo.mockClear()
    playbackMarker.remove.mockClear()
    playbackMarker.setLngLat.mockClear()
    navigationMarker.addTo.mockClear()
    navigationMarker.getElement.mockClear()
    navigationMarker.remove.mockClear()
    navigationMarker.setLngLat.mockClear()
    markerElement.addEventListener.mockClear()
    markerElement.removeEventListener.mockClear()
    popup.setDOMContent.mockClear()
    popup.getElement.mockClear()
    popup.on.mockClear()
    popupContent.content = null
    map.reset()
    navigationMap.reset()
    navigationEventHandlers.clear()
    for (const value of Object.values(map)) {
      if (typeof value?.mockClear === 'function') value.mockClear()
    }
    for (const value of Object.values(navigationMap)) {
      if (typeof value?.mockClear === 'function') value.mockClear()
    }
    navigationMap.touchZoomRotate.disableRotation.mockClear()
    navigationMap.scrollZoom.enable.mockClear()
  })

  test('renders an equal-size MapLibre preview with the activity route and cursor picker', async () => {
    const user = userEvent.setup()
    const onSetCourseLocation = vi.fn()
    const onDeleteCourseLocation = vi.fn()
    render(
      <VideoSyncPreviewScreens
        activity={{
          trim_end_seconds: 4,
          sample_elapsed_seconds: [0, 1, 2, 3, 4],
          sample_course_points: [
            [47.37, 8.53],
            [47.38, 8.54],
            [null, null],
            [47.39, 8.55],
            [47.4, 8.56],
          ],
          speed: [4, 6, 6, 6, 6],
        }}
        detection={{
          availability: { speed: true, heading: false, course: true },
          graphSeries: { speed: [], turning: [] },
          location: { id: 'detected-course-location', type: 'location', time: 0.5 },
          stops: [],
          turns: [],
        }}
        displayScale={0.5}
        onSetCourseLocation={onSetCourseLocation}
        onDeleteCourseLocation={onDeleteCourseLocation}
        previewSecond={0.5}
        sceneSize={{ width: 1920, height: 1080 }}
        setSceneElement={() => {}}
      />,
    )

    const pair = screen.getByTestId('video-sync-preview-screens')
    const video = screen.getByTestId('video-sync-video-screen')
    const mapScreen = screen.getByTestId('video-sync-map-screen')
    expect(pair).toHaveStyle({ width: '1928px', height: '540px', gap: '8px' })
    expect(video).toHaveStyle({ width: '960px', height: '540px' })
    expect(mapScreen).toHaveStyle({ width: '960px', height: '540px' })
    expect(video.nextElementSibling).toBe(mapScreen)
    expect(screen.getByTestId('video-sync-navigation-map')).toHaveClass('aspect-square')
    const speedCanvas = screen.getByLabelText('Speed preview')
    expect(screen.getByTestId('video-sync-speed-diagnostic')).toContainElement(speedCanvas)
    expect(attachSpeedCanvas).toHaveBeenCalledWith('video-sync-speed', speedCanvas)
    expect(useWasmWidgets).toHaveBeenLastCalledWith(
      expect.objectContaining({
        activity: expect.objectContaining({ speed: [4, 6, 6, 6, 6] }),
        second: 0.5,
        defaultFont: 'JetBrains Mono.ttf',
        scene: expect.objectContaining({ width: 1920, height: 1080, scale: 0.5 }),
        widgets: [
          expect.objectContaining({
            type: 'speed',
            data: expect.objectContaining({ display_type: 'text', decimals: 1, display_unit: 'kmh', show_units: true, show_icon: false }),
          }),
        ],
      }),
    )
    await waitFor(() => expect(markerOptions).toHaveBeenCalledWith({ color: 'var(--color-video-sync-location)', scale: 1, draggable: true }))

    act(() => markerEventHandlers.get('dragend')())
    expect(onSetCourseLocation).toHaveBeenCalledWith(0.5)

    act(() => popupContent.content.click())
    expect(onDeleteCourseLocation).toHaveBeenCalledOnce()

    await waitFor(() => expect(map.setStyle).toHaveBeenCalledWith('http://127.0.0.1:3210/styles/liberty'))
    await waitFor(() => expect(navigationMap.setStyle).toHaveBeenCalledWith('http://127.0.0.1:3210/styles/liberty'))
    expect(navigationMap.touchZoomRotate.disableRotation).toHaveBeenCalledOnce()
    expect(navigationMap.jumpTo).toHaveBeenCalledWith(
      expect.objectContaining({
        center: [8.535, 47.375],
        pitch: 40,
        padding: { top: 144, right: 0, bottom: 0, left: 0 },
      }),
    )
    expect(navigationMap.setTransformCameraUpdate.mock.calls[0][0]()).toEqual({
      center: { lng: 8.535, lat: 47.375 },
      bearing: expect.any(Number),
    })
    expect(navigationMarker.setLngLat).toHaveBeenCalledWith([8.535, 47.375])
    act(() => eventHandlers.get('style.load')())
    expect(map.addSource).toHaveBeenCalledWith(
      'activity-course',
      expect.objectContaining({
        data: expect.objectContaining({
          geometry: {
            type: 'MultiLineString',
            coordinates: [
              [
                [8.53, 47.37],
                [8.54, 47.38],
              ],
              [
                [8.55, 47.39],
                [8.56, 47.4],
              ],
            ],
          },
        }),
      }),
    )
    act(() => navigationEventHandlers.get('style.load')())
    expect(navigationMap.addSource).toHaveBeenCalledWith('activity-course', expect.any(Object))

    act(() => eventHandlers.get('mousemove')({ point: { x: 85.35, y: 473.75 } }))
    expect(marker.addTo).toHaveBeenCalledWith(map)
    act(() => eventHandlers.get('click')({ point: { x: 85.35, y: 473.75 } }))
    const setLocationButton = screen.getByRole('button', { name: 'Set location' })
    expect(setLocationButton).toHaveClass('text-video-sync-location')
    await user.click(setLocationButton)
    expect(onSetCourseLocation).toHaveBeenCalledWith(0.5)
    expect(screen.queryByRole('button', { name: 'Set location' })).not.toBeInTheDocument()
  })

  test('moves the playback marker without recreating the map or course', async () => {
    const activity = {
      trim_end_seconds: 1,
      sample_elapsed_seconds: [0, 1],
      sample_course_points: [
        [47.37, 8.53],
        [47.38, 8.54],
      ],
      speed: [4, 5],
    }
    const renderPreview = (previewSecond) => (
      <VideoSyncPreviewScreens
        activity={activity}
        detection={null}
        displayScale={1}
        previewSecond={previewSecond}
        sceneSize={{ width: 100, height: 100 }}
        setSceneElement={() => {}}
      />
    )
    const { rerender } = render(renderPreview(0))

    await waitFor(() => expect(playbackMarker.setLngLat).toHaveBeenCalledWith([8.53, 47.37]))
    const playbackMarkerElement = markerOptions.mock.calls.find(
      ([options]) => options?.element?.className.includes('bg-[#EF6C15]') && !options.element.className.includes('video-sync-navigation-marker'),
    )[0].element
    expect(playbackMarkerElement.className).toContain('bg-[#EF6C15]')
    expect(playbackMarkerElement.className).toContain('border-1')
    expect(playbackMarkerElement.className).toContain('shadow-[0_0_0_8px_rgba(239,108,21,0.35)]')
    await waitFor(() => expect(map.setStyle).toHaveBeenCalled())
    act(() => eventHandlers.get('style.load')())
    playbackMarker.setLngLat.mockClear()

    rerender(renderPreview(0.5))

    expect(playbackMarker.setLngLat).toHaveBeenCalledOnce()
    expect(playbackMarker.setLngLat).toHaveBeenCalledWith([8.535, 47.375])
    expect(mapOptions).toHaveBeenCalledTimes(2)
    expect(map.addSource).toHaveBeenCalledOnce()
    expect(source.setData).not.toHaveBeenCalled()
  })

  test('starts in Zurich, loads cached styles, and switches among all OpenFreeMap styles', async () => {
    const user = userEvent.setup()
    render(
      <VideoSyncPreviewScreens
        activity={null}
        detection={null}
        displayScale={1}
        previewSecond={0}
        sceneSize={{ width: 100, height: 100 }}
        setSceneElement={() => {}}
      />,
    )

    await waitFor(() =>
      expect(mapOptions).toHaveBeenCalledWith(
        expect.objectContaining({ center: [8.5417, 47.3769], zoom: 13, style: { version: 8, sources: {}, layers: [] } }),
      ),
    )
    await waitFor(() => expect(map.setStyle).toHaveBeenCalledWith('http://127.0.0.1:3210/styles/liberty'))

    await user.click(screen.getByRole('combobox', { name: 'Map style' }))
    await user.click(screen.getByRole('option', { name: 'Fiord' }))
    await waitFor(() => expect(map.setStyle).toHaveBeenCalledWith('http://127.0.0.1:3210/styles/fiord'))
    expect(navigationMap.setStyle).toHaveBeenCalledWith('http://127.0.0.1:3210/styles/fiord')
    expect(setPreference).toHaveBeenCalledWith('sync-map-style', 'fiord')
  })

  test('loads the persisted map style when the preview starts', async () => {
    getPreference.mockResolvedValue('dark')

    render(
      <VideoSyncPreviewScreens
        activity={null}
        detection={null}
        displayScale={1}
        previewSecond={0}
        sceneSize={{ width: 100, height: 100 }}
        setSceneElement={() => {}}
      />,
    )

    await waitFor(() => expect(getPreference).toHaveBeenCalledWith('sync-map-style'))
    await waitFor(() => expect(map.setStyle).toHaveBeenCalledWith('http://127.0.0.1:3210/styles/dark'))
    expect(screen.getByRole('combobox', { name: 'Map style' })).toHaveTextContent('Dark')
  })

  test('draws the first installed style when the persisted one is gone', async () => {
    getPreference.mockResolvedValue('uninstalled')

    render(
      <VideoSyncPreviewScreens
        activity={null}
        detection={null}
        displayScale={1}
        previewSecond={0}
        sceneSize={{ width: 100, height: 100 }}
        setSceneElement={() => {}}
      />,
    )

    await waitFor(() => expect(map.setStyle).toHaveBeenCalledWith('http://127.0.0.1:3210/styles/liberty'))
    expect(screen.getByRole('combobox', { name: 'Map style' })).toHaveTextContent('Liberty')
  })

  test('offers only vector styles, and draws the first one for a persisted satellite style', async () => {
    const user = userEvent.setup()
    getPreference.mockResolvedValue('satellite')

    render(
      <VideoSyncPreviewScreens
        activity={null}
        detection={null}
        displayScale={1}
        previewSecond={0}
        sceneSize={{ width: 100, height: 100 }}
        setSceneElement={() => {}}
      />,
    )

    await waitFor(() => expect(getPreference).toHaveBeenCalledWith('sync-map-style'))
    await waitFor(() => expect(map.setStyle).toHaveBeenCalledWith('http://127.0.0.1:3210/styles/liberty'))
    expect(map.setStyle).not.toHaveBeenCalledWith('http://127.0.0.1:3210/styles/satellite')
    await user.click(screen.getByRole('combobox', { name: 'Map style' }))
    expect(screen.getAllByRole('option').map((option) => option.textContent)).toEqual(['Liberty', 'Bright', 'Dark', 'Fiord', 'Positron'])
  })

  test('resizes the mounted map once while preserving its fitted camera', async () => {
    render(
      <VideoSyncPreviewScreens
        activity={{
          trim_end_seconds: 1,
          sample_elapsed_seconds: [0, 1],
          sample_course_points: [
            [47.37, 8.53],
            [47.38, 8.54],
          ],
          speed: [4, 5],
        }}
        detection={null}
        displayScale={1}
        previewSecond={0}
        sceneSize={{ width: 100, height: 100 }}
        setSceneElement={() => {}}
      />,
    )

    await waitFor(() => expect(map.setStyle).toHaveBeenCalled())
    act(() => eventHandlers.get('style.load')())
    const fitCount = map.fitBounds.mock.calls.length

    act(() => {
      resizeObserver.callbacks.forEach((callback) => {
        callback([])
        callback([])
        callback([])
      })
    })

    await waitFor(() => expect(map.resize).toHaveBeenCalledOnce())
    expect(map.fitBounds).toHaveBeenCalledTimes(fitCount)
    expect(map.remove).not.toHaveBeenCalled()
  })
})
