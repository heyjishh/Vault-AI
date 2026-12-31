/** Client role/link rules shared by the Clients tab and the
 *  Overview picker. The API gate is the authority — these only
 *  decide what the UI offers (viewer read-only, editor writes,
 *  owner deletes; spec Permissions). */
import type { Client, Matter, Space } from '../api/types'

export function spaceRole(
  spaces: Space[], spaceId: string | null | undefined, userId?: string,
): string | undefined {
  if (!spaceId || !userId) return undefined
  return spaces.find((s) => s.id === spaceId)
    ?.members.find((m) => m.user_id === userId)?.role
}

export const canWriteClients = (role?: string) =>
  role === 'owner' || role === 'editor'

export const canDeleteClients = (role?: string) => role === 'owner'

/** Matters linked to one client (the Clients tab's linked cases). */
export const linkedCases = <T extends Pick<Matter, 'client_id'>>(
  clientId: string, matters: T[],
) => matters.filter((m) => m.client_id === clientId)

/** What an Overview save sends for the client link. The picker
 *  replaces the free-text `client` on first pick — until then the
 *  old text is shown and saving other details sends no client keys,
 *  so it survives untouched. Picking syncs the displayed name from
 *  the client record (headers elsewhere still read `client`);
 *  unlinking clears it rather than leaving a stale name. */
export function clientLinkPatch(
  matter: Pick<Matter, 'client' | 'client_id'>,
  pickedId: string,
  clients: Pick<Client, 'id' | 'name'>[],
): { client_id?: string | null; client?: string } {
  if (pickedId === (matter.client_id ?? '')) {
    const current = clients.find((c) => c.id === pickedId)
    // Same client, renamed since: re-sync the displayed name.
    // List not loaded: no-op, never wipe link or text.
    return current && current.name !== matter.client
      ? { client_id: pickedId, client: current.name }
      : {}
  }
  if (!pickedId) return { client_id: null, client: '' }
  const picked = clients.find((c) => c.id === pickedId)
  // Unknown id (deleted after load): let the server refuse plainly.
  return picked
    ? { client_id: pickedId, client: picked.name }
    : { client_id: pickedId }
}
