export interface Language {
  code: string
  name: string
  native_name: string
}

export interface LanguageListResponse {
  languages: Language[]
  total: number
}

export type TranslationEngine = 'indictrans2' | 'libretranslate'

export interface TranslationRequest {
  text: string
  source_language: string
  target_language: string
  engine: TranslationEngine
  matter_id?: string | null
  save_history?: boolean
}

export interface TranslationResponse {
  translated_text: string
  source_language: string
  target_language: string
  detected_language?: string | null
  translation_id: string
  matter_id?: string | null
  created_at: string
  history_saved?: boolean | null
  history_error?: string | null
}

export interface TranslationHistoryItem {
  id: string
  source_text: string
  translated_text: string
  source_language: string
  target_language: string
  matter_id: string | null
  created_at: string
}

export interface TranslationHistoryResponse {
  items: TranslationHistoryItem[]
  total: number
  limit: number
  offset: number
}

export interface DocumentUploadResponse {
  filename: string
  file_type: string
  file_size: number
  extracted_text: string
  matter_id?: string | null
  message: string
}

export interface MessageResponse {
  message: string
}

export class ApiError extends Error {
  readonly status: number

  constructor(
    message: string,
    status: number,
  ) {
    super(message)
    this.name = 'ApiError'
    this.status = status
  }
}

const apiBaseUrl = (import.meta.env.VITE_API_BASE_URL ?? '/transform-api').replace(/\/+$/, '')

function getErrorDetail(payload: unknown): string | undefined {
  if (!payload || typeof payload !== 'object' || !('detail' in payload)) return undefined

  const detail = payload.detail
  if (typeof detail === 'string') return detail
  if (!Array.isArray(detail)) return undefined

  const messages = detail.flatMap((item: unknown) => {
    if (!item || typeof item !== 'object' || !('msg' in item)) return []
    return typeof item.msg === 'string' ? [item.msg] : []
  })
  return messages.length > 0 ? messages.join(' ') : undefined
}

export async function apiRequest<T>(path: string, init?: RequestInit): Promise<T> {
  const headers = new Headers(init?.headers)
  if (!headers.has('Authorization')) {
    const accessToken = window.localStorage.getItem('jurisvault.access')
    if (accessToken) headers.set('Authorization', `Bearer ${accessToken}`)
  }

  let response: Response
  try {
    response = await fetch(`${apiBaseUrl}${path}`, { ...init, headers })
  } catch {
    throw new ApiError('Could not connect to the Transform backend.', 0)
  }

  if (!response.ok) {
    let payload: unknown
    try {
      payload = await response.json()
    } catch {
      payload = undefined
    }

    const message = getErrorDetail(payload) ?? `Request failed with HTTP ${response.status}.`
    throw new ApiError(message, response.status)
  }

  try {
    return await response.json() as T
  } catch {
    throw new ApiError('The backend returned an invalid response.', response.status)
  }
}
