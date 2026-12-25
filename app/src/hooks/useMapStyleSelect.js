import { useEffect, useState } from 'react'
import { listMapStyles } from '@/api/backend'
import useStore from '@/store/useStore'

/** @returns {object[]} The installed styles, empty until they load and outside the desktop app. */
function useInstalledMapStyles() {
  const [styles, setStyles] = useState([])
  useEffect(() => {
    let cancelled = false
    listMapStyles()
      .then((loaded) => {
        if (!cancelled) setStyles(loaded)
      })
      .catch((error) => {
        if (!cancelled) useStore.getState().setErrorMessage(error.message)
      })
    return () => {
      cancelled = true
    }
  }, [])
  return styles
}

/**
 * @param {object[]} styles Styles the picker offers.
 * @param {string|null} mapStyle The chosen style id, or null for the first offered style.
 * @returns {{options: {value: string, label: string}[], value: string|null, source: object|null}} Offered styles and the drawn one.
 */
function pickMapStyle(styles, mapStyle) {
  const drawn = styles.find((style) => style.id === mapStyle) ?? styles[0] ?? null
  return {
    options: styles.map((style) => ({ value: style.id, label: style.label })),
    value: drawn?.id ?? null,
    source: drawn?.source ?? null,
  }
}

/**
 * A map style picker over the installed styles. Names stay as their files give them, in every
 * language. A style that isn't installed draws the first installed one, as the backend resolves it,
 * so that is the one shown. Until the styles load, and outside the desktop app, none is.
 *
 * @param {string|null} mapStyle The chosen style id, or null for the first installed style.
 * @returns {{options: {value: string, label: string}[], value: string|null, source: object|null}} Installed styles, and the drawn one with its tile source.
 */
export function useMapStyleSelect(mapStyle) {
  return pickMapStyle(useInstalledMapStyles(), mapStyle)
}

/**
 * The same picker over the installed vector styles only, for MapLibre maps, which can't draw a
 * satellite style. A chosen style that isn't one of them draws the first vector style.
 *
 * @param {string|null} mapStyle The chosen style id, or null for the first vector style.
 * @returns {{options: {value: string, label: string}[], value: string|null, source: object|null}} Vector styles, and the drawn one.
 */
export function useVectorMapStyleSelect(mapStyle) {
  const styles = useInstalledMapStyles()
  return pickMapStyle(
    styles.filter((style) => style.source.kind === 'vector'),
    mapStyle,
  )
}
