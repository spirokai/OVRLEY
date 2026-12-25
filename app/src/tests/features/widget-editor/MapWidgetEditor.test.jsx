import { beforeAll, beforeEach, expect, test, vi } from 'vite-plus/test'
import { render, screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import MapWidgetEditor from '@/features/widget-editor/components/MapWidgetEditor'
import { createWidgetDefaults } from '@/lib/widget/widget-defaults'
import { listMapStyles } from '@/api/backend'

vi.mock('@/api/backend', () => ({ listMapStyles: vi.fn() }))
vi.mock('@/features/wasm-widgets/utils/webgl2Support', () => ({ getWebGl2Support: () => 'hardware' }))

const INSTALLED_STYLES = [
  {
    id: 'liberty',
    label: 'Liberty',
    background: [248, 244, 240],
    buildings: 'own',
    source: { kind: 'vector' },
    attribution: 'OpenFreeMap © OpenMapTiles © OpenStreetMap',
  },
  {
    id: 'satellite',
    label: 'Satellite',
    background: [0, 0, 0],
    buildings: 'none',
    source: { kind: 'satellite', max_zoom: 19, tile_size: 256 },
    attribution: 'Imagery provider',
  },
]
const VECTOR_ONLY_TOGGLES = ['Buildings', 'Paths', 'Labels', 'Local Names']

beforeAll(() => {
  globalThis.ResizeObserver = class ResizeObserver {
    observe() {}
    unobserve() {}
    disconnect() {}
  }
  HTMLElement.prototype.hasPointerCapture = vi.fn(() => false)
  HTMLElement.prototype.setPointerCapture = vi.fn()
  HTMLElement.prototype.releasePointerCapture = vi.fn()
  HTMLElement.prototype.scrollIntoView = vi.fn()
})

beforeEach(() => {
  listMapStyles.mockReset().mockResolvedValue(INSTALLED_STYLES)
})

function makeWidget(data) {
  return { id: 'map-1', type: 'map', data: { ...createWidgetDefaults({ type: 'map' }), ...data } }
}

function renderEditor(widget, updateWidgetData = vi.fn()) {
  return render(
    <MapWidgetEditor
      widget={widget}
      updateWidgetData={updateWidgetData}
      updateWidgetDraft={vi.fn()}
      commitWidgetDraft={vi.fn()}
      setNumericField={vi.fn()}
    />,
  )
}

/** @returns {HTMLElement} The map style picker, which sits under its field label. */
function styleSelect() {
  return within(screen.getByText('Map Style').parentElement.parentElement).getByRole('combobox')
}

/** @param {string} label A toggle's label. @returns {HTMLElement} The switch beside it. */
function toggle(label) {
  return within(screen.getByText(label).parentElement).getByRole('switch')
}

test('a satellite style disables the vector-only toggles and keeps their values', async () => {
  const updateWidgetData = vi.fn()
  renderEditor(makeWidget({ map_style: 'satellite', show_paths: true, show_labels: true, local_names: true }), updateWidgetData)

  await waitFor(() => expect(styleSelect()).toHaveTextContent('Satellite'))
  for (const label of VECTOR_ONLY_TOGGLES) expect(toggle(label)).toBeDisabled()
  expect(toggle('Paths')).toBeChecked()
  expect(toggle('Labels')).toBeChecked()
  expect(toggle('Local Names')).toBeChecked()
  expect(updateWidgetData).not.toHaveBeenCalled()
})

test('choosing a style keeps the picker contract and changes only map_style', async () => {
  const user = userEvent.setup()
  const updateWidgetData = vi.fn()
  renderEditor(makeWidget({ map_style: 'liberty' }), updateWidgetData)

  await waitFor(() => expect(styleSelect()).toHaveTextContent('Liberty'))
  for (const label of VECTOR_ONLY_TOGGLES) expect(toggle(label)).toBeEnabled()
  await user.click(styleSelect())
  await user.click(screen.getByRole('option', { name: 'Satellite' }))
  expect(updateWidgetData.mock.calls).toEqual([['map-1', { map_style: 'satellite' }]])
})
