import { prepareMapTiles } from '@/api/backend'

/**
 * The map fields that decide which tiles a route needs, besides its tile source and labels. Colours
 * share the same tiles.
 */
const TILE_FIELDS = [
  'width',
  'height',
  'camera_mode',
  'orientation',
  'pitch',
  'follow_zoom',
  'fixed_zoom',
  'fixed_pan_x',
  'fixed_pan_y',
  'show_full_activity',
]
/** A resize or a run of slider edits only downloads what it settles on. */
const SETTLE_MS = 500

/**
 * @param {string} activityId Native snapshot identity. @param {object[]} maps Effective map widgets. @param {object} scene Effective scene.
 * @param {number} rasterScale Session density, which sets the tile zoom.
 */
function request(activityId, maps, scene, rasterScale) {
  // Only a head start, since the preview fetches tiles on demand, so failures stay out of the session's errors.
  prepareMapTiles(activityId, maps, scene, rasterScale).catch((error) => console.warn(`Map route download: ${error?.message ?? error}`))
}

/**
 * What decides a map's tiles. Its style matters only through the tile source it resolves to, as the
 * backend resolves it, so vector styles share their tiles. Labels add the tiles their placements see,
 * and a satellite style draws none.
 * @param {object} map Effective map widget data. @param {object[]} styles Installed map styles.
 * @returns {Array} The map's tile identity.
 */
function mapTiles(map, styles) {
  const { source } = styles.find((style) => style.id === map.map_style) ?? styles[0]
  return [source, source.kind === 'vector' && map.show_labels, ...TILE_FIELDS.map((field) => map[field])]
}

/**
 * Keeps the background route download on what the session's maps need.
 * @returns {{update: Function, dispose: Function}} Download of one preview session.
 */
export function createMapDownload() {
  let requested = ''
  let requestedScene = null
  let requestedRasterScale = null
  let timer = null

  function stop() {
    clearTimeout(timer)
    if (requested !== '') request('', [], requestedScene, requestedRasterScale)
    requested = ''
  }

  return {
    /**
     * @param {object} snapshot Session snapshot with effective widgets, scene, density and activity.
     * @param {object[]|null} styles Installed map styles, null until they load. Nothing downloads before.
     */
    update({ widgets, scene, rasterScale, activityId }, styles) {
      const maps = widgets.filter((widget) => widget.type === 'map').map((widget) => widget.data)
      if (activityId === null || maps.length === 0) {
        stop()
        return
      }
      if (styles === null) return
      const wanted = JSON.stringify([activityId, scene, rasterScale, maps.map((map) => mapTiles(map, styles))])
      if (wanted === requested) return
      clearTimeout(timer)
      requested = wanted
      requestedScene = scene
      requestedRasterScale = rasterScale
      timer = setTimeout(() => request(activityId, maps, scene, rasterScale), SETTLE_MS)
    },
    dispose: stop,
  }
}
