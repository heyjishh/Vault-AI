/** Client role/link rules: `node --test src/lib/clients.test.ts`.
 *  Viewer read-only, editor writes, owner deletes; the Overview
 *  picker replaces free-text client only on an actual pick. */
import { test } from 'node:test'
import assert from 'node:assert/strict'
import {
  canDeleteClients, canWriteClients, clientLinkPatch, linkedCases, spaceRole,
} from './clients.ts'

const space = {
  id: 's1', name: 'Firm', owner_id: 'u-owner',
  members: [
    { user_id: 'u-owner', email: 'o@x.in', role: 'owner' },
    { user_id: 'u-editor', email: 'e@x.in', role: 'editor' },
    { user_id: 'u-viewer', email: 'v@x.in', role: 'viewer' },
  ],
  created_at: '', updated_at: '',
}

test('spaceRole finds the caller role, undefined for outsiders', () => {
  assert.equal(spaceRole([space], 's1', 'u-editor'), 'editor')
  assert.equal(spaceRole([space], 's1', 'u-viewer'), 'viewer')
  assert.equal(spaceRole([space], 's1', 'nobody'), undefined)
  assert.equal(spaceRole([space], 'other-space', 'u-owner'), undefined)
  assert.equal(spaceRole([space], null, 'u-owner'), undefined)
  assert.equal(spaceRole([], 's1', 'u-owner'), undefined)
})

test('viewer is read-only, editor writes, only owner deletes', () => {
  assert.equal(canWriteClients('viewer'), false)
  assert.equal(canWriteClients('editor'), true)
  assert.equal(canWriteClients('owner'), true)
  assert.equal(canWriteClients(undefined), false)
  assert.equal(canDeleteClients('viewer'), false)
  assert.equal(canDeleteClients('editor'), false)
  assert.equal(canDeleteClients('owner'), true)
  assert.equal(canDeleteClients(undefined), false)
})

test('linkedCases picks only matters linked to the client', () => {
  const matters = [
    { id: 'm1', client_id: 'c1' },
    { id: 'm2', client_id: 'c2' },
    { id: 'm3', client_id: null },
    { id: 'm4' },
    { id: 'm5', client_id: 'c1' },
  ]
  assert.deepEqual(linkedCases('c1', matters).map((m) => m.id), ['m1', 'm5'])
  assert.deepEqual(linkedCases('nope', matters), [])
})

const clients = [
  { id: 'c1', name: 'Acme Ltd' },
  { id: 'c2', name: 'Beta LLP' },
]

test('saving other details leaves old free text untouched', () => {
  // Not linked yet, picker left on "not linked": no client keys at
  // all, so the old text survives until a client is actually picked.
  assert.deepEqual(
    clientLinkPatch({ client: 'Old Text Co', client_id: null }, '', clients),
    {},
  )
  assert.deepEqual(
    clientLinkPatch({ client: '', client_id: undefined }, '', clients),
    {},
  )
})

test('picking a client replaces the free text with its name', () => {
  assert.deepEqual(
    clientLinkPatch({ client: 'Old Text Co', client_id: null }, 'c1', clients),
    { client_id: 'c1', client: 'Acme Ltd' },
  )
  // Switching clients re-syncs the displayed name too.
  assert.deepEqual(
    clientLinkPatch({ client: 'Acme Ltd', client_id: 'c1' }, 'c2', clients),
    { client_id: 'c2', client: 'Beta LLP' },
  )
})

test('unlinking clears the displayed name, no stale client', () => {
  assert.deepEqual(
    clientLinkPatch({ client: 'Acme Ltd', client_id: 'c1' }, '', clients),
    { client_id: null, client: '' },
  )
})

test('unchanged pick is a no-op unless the client was renamed', () => {
  assert.deepEqual(
    clientLinkPatch({ client: 'Acme Ltd', client_id: 'c1' }, 'c1', clients),
    {},
  )
  assert.deepEqual(
    clientLinkPatch({ client: 'Acme Old Name', client_id: 'c1' }, 'c1', clients),
    { client_id: 'c1', client: 'Acme Ltd' },
  )
  // Client list failed to load: never wipe the link or the text.
  assert.deepEqual(
    clientLinkPatch({ client: 'Acme Ltd', client_id: 'c1' }, 'c1', []),
    {},
  )
})

test('unknown picked id goes to the server for its plain refusal', () => {
  assert.deepEqual(
    clientLinkPatch({ client: 'Old Text Co', client_id: null }, 'gone', clients),
    { client_id: 'gone' },
  )
})
