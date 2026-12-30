import { useCallback, useEffect, useRef, useState } from 'react'
import type { ChangeEvent, DragEvent, ReactNode } from 'react'
import {
  ApiError,
  apiRequest,
} from './api'
import type {
  DocumentUploadResponse,
  Language,
  LanguageListResponse,
  MessageResponse,
  TranslationHistoryItem,
  TranslationHistoryResponse,
  TranslationRequest,
  TranslationEngine,
  TranslationResponse,
} from './api'
import './App.css'
import { privateVaultApi, vaultApi } from '../../api/client'
import type { DocumentInfo, PrivateDocMeta } from '../../api/types'

type IconName =
  | 'workspace'
  | 'chevron'
  | 'globe'
  | 'swap'
  | 'type'
  | 'mic'
  | 'file'
  | 'sparkle'
  | 'copy'
  | 'download'
  | 'trash'
  | 'shield'
  | 'clock'
  | 'more'
  | 'arrow'
  | 'close'

function Icon({ name, size = 18 }: { name: IconName; size?: number }) {
  const icons: Record<IconName, ReactNode> = {
    workspace: <><path d="M3 7.5A2.5 2.5 0 0 1 5.5 5H9l2 2h7.5A2.5 2.5 0 0 1 21 9.5v8a2.5 2.5 0 0 1-2.5 2.5h-13A2.5 2.5 0 0 1 3 17.5z" /><path d="M3 10h18" /></>,
    chevron: <path d="m7 10 5 5 5-5" />,
    globe: <><circle cx="12" cy="12" r="9" /><path d="M3 12h18M12 3a14 14 0 0 1 0 18M12 3a14 14 0 0 0 0 18" /></>,
    swap: <><path d="M4 8h15l-3-3M20 16H5l3 3" /><path d="m17 5 3 3-3 3M7 13l-3 3 3 3" /></>,
    type: <><rect x="3" y="4" width="18" height="16" rx="2" /><path d="M8 9h8M12 9v6m-2 0h4M6 7v10m12-10v10" /></>,
    mic: <><rect x="9" y="2" width="6" height="12" rx="3" /><path d="M5 10v2a7 7 0 0 0 14 0v-2M12 19v3M9 22h6" /></>,
    file: <><path d="M5 3h10l4 4v14H5z" /><path d="M14 3v5h5M8 13h8M8 17h6" /></>,
    sparkle: <><path d="m12 3 1.7 5.3L19 10l-5.3 1.7L12 17l-1.7-5.3L5 10l5.3-1.7zM19 16l.8 2.2L22 19l-2.2.8L19 22l-.8-2.2L16 19l2.2-.8z" /></>,
    copy: <><rect x="8" y="8" width="13" height="13" rx="2" /><path d="M16 8V5a2 2 0 0 0-2-2H5a2 2 0 0 0-2 2v9a2 2 0 0 0 2 2h3" /></>,
    download: <><path d="M12 3v12m-4-4 4 4 4-4" /><path d="M4 17v4h16v-4" /></>,
    trash: <><path d="M4 7h16M10 11v6m4-6v6M6 7l1 14h10l1-14M9 7V4h6v3" /></>,
    shield: <><path d="m12 3 8 3v5c0 5-3.4 8.2-8 10-4.6-1.8-8-5-8-10V6z" /><path d="m9 12 2 2 4-4" /></>,
    clock: <><circle cx="12" cy="12" r="9" /><path d="M12 7v5l3 2" /></>,
    more: <><circle cx="5" cy="12" r="1" /><circle cx="12" cy="12" r="1" /><circle cx="19" cy="12" r="1" /></>,
    arrow: <><path d="M5 12h14m-6-6 6 6-6 6" /></>,
    close: <><path d="m6 6 12 12M18 6 6 18" /></>,
  }

  return (
    <svg
      aria-hidden="true"
      width={size}
      height={size}
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      strokeWidth="1.7"
      strokeLinecap="round"
      strokeLinejoin="round"
    >
      {icons[name]}
    </svg>
  )
}

const fallbackLanguages: Language[] = [
  { code: 'en', name: 'English', native_name: 'English' },
  { code: 'fr', name: 'French', native_name: 'Français' },
  { code: 'hi', name: 'Hindi', native_name: 'हिन्दी' },
  { code: 'bn', name: 'Bengali', native_name: 'Bengali' },
  { code: 'mr', name: 'Marathi', native_name: 'Marathi' },
  { code: 'te', name: 'Telugu', native_name: 'Telugu' },
  { code: 'ta', name: 'Tamil', native_name: 'Tamil' },
  { code: 'gu', name: 'Gujarati', native_name: 'Gujarati' },
  { code: 'kn', name: 'Kannada', native_name: 'Kannada' },
  { code: 'ml', name: 'Malayalam', native_name: 'Malayalam' },
  { code: 'pa', name: 'Punjabi', native_name: 'Punjabi' },
  { code: 'ur', name: 'Urdu', native_name: 'Urdu' },
]

const speechLocales: Record<string, string> = {
  hi: 'hi-IN',
  en: 'en-US',
  bn: 'bn-IN',
}

const matters = [
  { id: 'Commercial Agreement', name: 'Commercial Agreement' },
  { id: 'Employment Dispute', name: 'Employment Dispute' },
  { id: 'Property Dispute', name: 'Property Dispute' },
  { id: 'Legal Notice', name: 'Legal Notice' },
]

export interface TransformMatterOption {
  id: string
  name: string
}

interface AppProps {
  matterOptions?: TransformMatterOption[]
  selectedMatterId?: string
  onMatterChange?: (matterId: string) => void
}

type NoticeKind = 'success' | 'error' | 'info'

function getErrorMessage(error: unknown): string {
  return error instanceof Error ? error.message : 'An unexpected error occurred.'
}

function formatLanguage(code: string, languages: Language[]): string {
  if (code === 'auto') return 'Auto Detect'
  return languages.find((language) => language.code === code)?.name ?? code
}

function formatDate(value: string): string {
  const date = new Date(value)
  return Number.isNaN(date.getTime())
    ? value
    : new Intl.DateTimeFormat(undefined, { dateStyle: 'medium', timeStyle: 'short' }).format(date)
}

function splitDocumentText(text: string, limit = 45_000): string[] {
  const parts: string[] = []
  let remaining = text
  while (remaining.length > limit) {
    let splitAt = remaining.lastIndexOf('\n\n', limit)
    if (splitAt < limit / 2) splitAt = remaining.lastIndexOf('\n', limit)
    if (splitAt < limit / 2) splitAt = remaining.lastIndexOf(' ', limit)
    if (splitAt < 1) splitAt = limit
    if (splitAt > 0 && splitAt < remaining.length
      && /[\uD800-\uDBFF]/.test(remaining[splitAt - 1])
      && /[\uDC00-\uDFFF]/.test(remaining[splitAt])) splitAt -= 1
    parts.push(remaining.slice(0, splitAt))
    remaining = remaining.slice(splitAt)
  }
  if (remaining) parts.push(remaining)
  return parts
}

type SpeechRecognitionResultEvent = Event & {
  resultIndex: number
  results: ArrayLike<ArrayLike<{ transcript: string }>>
}

type SpeechRecognitionLike = {
  lang: string
  continuous: boolean
  interimResults: boolean
  onresult: ((event: SpeechRecognitionResultEvent) => void) | null
  onerror: (() => void) | null
  onend: (() => void) | null
  start: () => void
  stop: () => void
}

type SpeechWindow = Window & {
  SpeechRecognition?: new () => SpeechRecognitionLike
  webkitSpeechRecognition?: new () => SpeechRecognitionLike
}

function CourthouseIllustration() {
  return (
    <div className="hero-art" aria-hidden="true">
      <svg className="courthouse" viewBox="0 0 430 190" fill="none">
        <path d="M23 70 215 10l192 60" stroke="currentColor" strokeWidth="8" />
        <path d="M42 76h346M48 164h336M34 177h362" stroke="currentColor" strokeWidth="7" />
        {[75, 144, 213, 282, 351].map((x) => (
          <g key={x}>
            <path d={`M${x} 82v77`} stroke="currentColor" strokeWidth="20" />
            <path d={`M${x - 12} 92v57`} stroke="#fff" strokeOpacity=".7" strokeWidth="2" />
          </g>
        ))}
        <path d="M25 70h380v9H25z" fill="#fff" fillOpacity=".56" />
      </svg>
      <div className="hero-motto">Bridge Languages.<br />Build Understanding.</div>
      <svg className="justice-scales" viewBox="0 0 150 150" fill="none">
        <path d="M76 16v99M54 38h45M76 17l-8 12h16zM55 38 35 78m20-40 21 40m-21-5c-18 0-28 9-28 17h56c0-8-10-17-28-17ZM99 38 79 78m20-40 21 40M99 73c-18 0-28 9-28 17h56c0-8-10-17-28-17ZM55 119h43m-34 8h25" stroke="currentColor" strokeWidth="3.5" strokeLinecap="round" strokeLinejoin="round" />
      </svg>
      <div className="law-books"><span /><span /><span /></div>
    </div>
  )
}

function App({ matterOptions, selectedMatterId, onMatterChange }: AppProps = {}) {
  const [documentSource, setDocumentSource] = useState<'upload' | 'vault' | 'private'>('upload')
  const [vaultDocuments, setVaultDocuments] = useState<DocumentInfo[]>([])
  const [privateDocuments, setPrivateDocuments] = useState<PrivateDocMeta[]>([])
  const [selectedDocumentIds, setSelectedDocumentIds] = useState<string[]>([])
  const [documentTranslations, setDocumentTranslations] = useState<Array<{ id: string; title: string; text: string }>>([])
  const [languages, setLanguages] = useState(fallbackLanguages)
  const [languagesLoading, setLanguagesLoading] = useState(true)
  const [sourceLanguage, setSourceLanguage] = useState('auto')
  const [targetLanguage, setTargetLanguage] = useState('hi')
  const [engine, setEngine] = useState<TranslationEngine>('indictrans2')
  const [sourceText, setSourceText] = useState('')
  const [translation, setTranslation] = useState<TranslationResponse | null>(null)
  const [matter, setMatter] = useState(selectedMatterId ?? '')
  const [selectedFile, setSelectedFile] = useState<File | null>(null)
  const [isRecording, setIsRecording] = useState(false)
  const [statusMessage, setStatusMessage] = useState('')
  const [statusKind, setStatusKind] = useState<NoticeKind>('info')
  const [translationLoading, setTranslationLoading] = useState(false)
  const [uploading, setUploading] = useState(false)
  const [recentTranslations, setRecentTranslations] = useState<TranslationHistoryItem[]>([])
  const [historyLoading, setHistoryLoading] = useState(true)
  const [historyError, setHistoryError] = useState('')
  const [historyTotal, setHistoryTotal] = useState(0)
  const [historyLimit, setHistoryLimit] = useState(20)
  const [openHistoryMenuId, setOpenHistoryMenuId] = useState<string | null>(null)
  const [historyDetail, setHistoryDetail] = useState<TranslationHistoryItem | null>(null)
  const fileInputRef = useRef<HTMLInputElement>(null)
  const recognitionRef = useRef<SpeechRecognitionLike | null>(null)
  const translationRequestRef = useRef<AbortController | null>(null)
  const translationSequenceRef = useRef(0)
  const inFlightKeyRef = useRef('')
  const translatedText = documentTranslations.length
    ? documentTranslations.map((item) => `## ${item.title}\n\n${item.text}`).join('\n\n---\n\n')
    : translation?.translated_text ?? ''

  useEffect(() => {
    let active = true
    if (documentSource === 'vault') {
      void vaultApi.list().then((docs) => { if (active) setVaultDocuments(docs) })
        .catch((error) => { if (active) showNotice(getErrorMessage(error), 'error') })
    } else if (documentSource === 'private') {
      void privateVaultApi.status().then(async (status) => {
        if (!status.unlocked) throw new Error('Unlock your Private Vault to browse its documents.')
        const docs = await privateVaultApi.list()
        if (active) setPrivateDocuments(docs)
      }).catch((error) => { if (active) showNotice(getErrorMessage(error), 'error') })
    }
    setSelectedDocumentIds([])
    setDocumentTranslations([])
    return () => { active = false }
  }, [documentSource])

  useEffect(() => {
    if (selectedMatterId !== undefined) setMatter(selectedMatterId)
  }, [selectedMatterId])

  useEffect(() => {
    let active = true
    const fetchLanguages = async () => {
      try {
        const result = await apiRequest<LanguageListResponse>('/api/v1/languages/')
        if (!Array.isArray(result.languages)) {
          throw new ApiError('The backend returned an invalid language list.', 200)
        }
        if (!active) return
        setLanguages(result.languages)
        if (!result.languages.some((language) => language.code === 'hi')) {
          setTargetLanguage(result.languages[0]?.code ?? '')
        }
        setStatusMessage('')
      } catch (error) {
        if (active) {
          setStatusKind('error')
          setStatusMessage(`Could not load languages from the backend. ${getErrorMessage(error)}`)
        }
      } finally {
        if (active) setLanguagesLoading(false)
      }
    }

    void fetchLanguages()
    return () => {
      active = false
    }
  }, [])

  const loadHistory = useCallback(async (limit: number) => {
    try {
      const query = new URLSearchParams({ limit: String(limit), offset: '0' })
      const result = await apiRequest<TranslationHistoryResponse>(
        `/api/v1/translations/history?${query.toString()}`,
      )
      setRecentTranslations(result.items)
      setHistoryTotal(result.total)
    } catch (error) {
      setHistoryError(`Could not load recent translations. ${getErrorMessage(error)}`)
    } finally {
      setHistoryLoading(false)
    }
  }, [])

  useEffect(() => {
    let active = true
    const fetchRecent = async () => {
      const query = new URLSearchParams({ limit: String(historyLimit), offset: '0' })
      try {
        const result = await apiRequest<TranslationHistoryResponse>(
          `/api/v1/translations/history?${query.toString()}`,
        )
        if (!active) return
        setRecentTranslations(result.items)
        setHistoryTotal(result.total)
        setHistoryError('')
      } catch (error) {
        if (active) setHistoryError(`Could not load recent translations. ${getErrorMessage(error)}`)
      } finally {
        if (active) setHistoryLoading(false)
      }
    }

    void fetchRecent()
    return () => {
      active = false
    }
  }, [historyLimit])

  const showNotice = (message: string, kind: NoticeKind = 'info') => {
    setStatusKind(kind)
    setStatusMessage(message)
  }

  const handleSwap = () => {
    if (sourceLanguage === 'auto') return
    setSourceLanguage(targetLanguage)
    setTargetLanguage(sourceLanguage)
    setTranslation(null)
    setDocumentTranslations([])
  }

  const handleClear = () => {
    if (isRecording) recognitionRef.current?.stop()
    setIsRecording(false)
    setSourceText('')
    setTranslation(null)
    setDocumentTranslations([])
    setSelectedDocumentIds([])
    setSelectedFile(null)
    setStatusMessage('')
    if (fileInputRef.current) fileInputRef.current.value = ''
  }

  const copyText = async (text: string) => {
    if (!text) return
    try {
      await navigator.clipboard.writeText(text)
      showNotice('Copied to clipboard.', 'success')
    } catch {
      showNotice('Clipboard access is unavailable in this browser.', 'error')
    }
  }

  const downloadText = (text: string, filename: string) => {
    if (!text) return
    const blob = new Blob([text], { type: 'text/plain;charset=utf-8' })
    const url = URL.createObjectURL(blob)
    const link = document.createElement('a')
    link.href = url
    link.download = filename
    link.click()
    URL.revokeObjectURL(url)
  }

  const handleTranslate = async () => {
    if (inFlightKeyRef.current) return
    const fromRepository = documentSource !== 'upload'
    if (fromRepository && !selectedDocumentIds.length) {
      showNotice('Select at least one document to translate.', 'error')
      return
    }
    if (!fromRepository && !sourceText.trim()) return

    const body: TranslationRequest = {
      text: sourceText,
      source_language: sourceLanguage,
      target_language: targetLanguage,
      engine,
      matter_id: matter || null,
    }
    const requestKey = JSON.stringify(body)
    const controller = new AbortController()
    translationRequestRef.current = controller
    inFlightKeyRef.current = requestKey
    const sequence = ++translationSequenceRef.current
    setTranslationLoading(true)
    setStatusMessage('')

    try {
      if (fromRepository) {
        const translated: Array<{ id: string; title: string; text: string }> = []
        for (const id of selectedDocumentIds) {
          const document = documentSource === 'vault'
            ? await vaultApi.content(id)
            : await privateVaultApi.content(id)
          if (!document.text.trim()) throw new Error(`${document.title} has no extractable text to translate.`)
          const translatedParts: string[] = []
          for (const text of splitDocumentText(document.text)) {
            const result = await apiRequest<TranslationResponse>('/api/v1/translations/translate', {
              method: 'POST',
              headers: { 'Content-Type': 'application/json' },
              body: JSON.stringify({
                text,
                source_language: sourceLanguage,
                target_language: targetLanguage,
                engine,
                matter_id: matter || null,
                save_history: false,
              }),
              signal: controller.signal,
            })
            translatedParts.push(result.translated_text)
          }
          translated.push({ id, title: document.title, text: translatedParts.join('') })
        }
        if (sequence !== translationSequenceRef.current) return
        setDocumentTranslations(translated)
        setTranslation(null)
        showNotice(`${translated.length} document${translated.length === 1 ? '' : 's'} translated.`, 'success')
        return
      }
      const result = await apiRequest<TranslationResponse>('/api/v1/translations/translate', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify(body),
        signal: controller.signal,
      })
      if (sequence !== translationSequenceRef.current) return
      setTranslation(result)
      showNotice(
        result.history_error ? `Translation complete. ${result.history_error}` : 'Translation complete.',
        result.history_error ? 'info' : 'success',
      )
      setHistoryLoading(true)
      void loadHistory(historyLimit)
    } catch (error) {
      if (controller.signal.aborted || sequence !== translationSequenceRef.current) return
      const message = getErrorMessage(error)
      showNotice(message, 'error')
    } finally {
      if (sequence === translationSequenceRef.current) {
        inFlightKeyRef.current = ''
        setTranslationLoading(false)
      }
    }
  }

  const saveTranslatedDocuments = async () => {
    if (!documentTranslations.length || uploading) return
    setUploading(true)
    try {
      for (const item of documentTranslations) {
        const fileName = `${item.title.replace(/[\\/:*?"<>|]/g, '_')}-${targetLanguage}.txt`
        if (documentSource === 'vault') {
          await vaultApi.uploadText(`${item.title} (${targetLanguage})`, fileName, item.text, matter || undefined)
        } else {
          await privateVaultApi.upload({ title: `${item.title} (${targetLanguage})`, file_name: fileName, text: item.text })
        }
      }
      showNotice(`Saved ${documentTranslations.length} translated document${documentTranslations.length === 1 ? '' : 's'} to ${documentSource === 'vault' ? 'Vault' : 'Private Vault'}.`, 'success')
    } catch (error) {
      showNotice(getErrorMessage(error), 'error')
    } finally {
      setUploading(false)
    }
  }

  useEffect(() => () => translationRequestRef.current?.abort(), [])
  const startRecording = () => {
    if (isRecording) {
      recognitionRef.current?.stop()
      return
    }
    const SpeechRecognition =
      (window as SpeechWindow).SpeechRecognition ??
      (window as SpeechWindow).webkitSpeechRecognition
    if (!SpeechRecognition) {
      showNotice('Speech-to-text is not supported by this browser.', 'error')
      return
    }
    const recognition = new SpeechRecognition()
    recognition.lang =
      sourceLanguage === 'auto'
        ? navigator.language
        : speechLocales[sourceLanguage] ?? navigator.language
    recognition.continuous = true
    recognition.interimResults = true
    const existingText = sourceText
    recognition.onresult = (event) => {
      const transcript = Array.from(event.results)
        .map((result) => result[0]?.transcript ?? '')
        .join('')
      setSourceText(`${existingText}${existingText ? ' ' : ''}${transcript}`)
      setTranslation(null)
    }
    recognition.onerror = () => {
      setIsRecording(false)
      showNotice('Microphone access failed. Check your browser permissions.', 'error')
    }
    recognition.onend = () => setIsRecording(false)
    recognitionRef.current = recognition
    try {
      recognition.start()
      setIsRecording(true)
      showNotice('Listening… speak clearly into your microphone.')
    } catch {
      setIsRecording(false)
      showNotice('Could not start speech recognition. Please try again.', 'error')
    }
  }

  const uploadDocument = async (file: File | undefined) => {
    if (!file || uploading) return
    const extension = file.name.split('.').pop()?.toLowerCase()
    if (!extension || !['pdf', 'docx', 'txt'].includes(extension)) {
      showNotice('Choose a PDF, DOCX, or TXT file.', 'error')
      return
    }

    const mimeTypes: Record<string, string> = {
      pdf: 'application/pdf',
      docx: 'application/vnd.openxmlformats-officedocument.wordprocessingml.document',
      txt: 'text/plain',
    }
    setSelectedFile(file)
    setUploading(true)
    showNotice('Uploading and extracting document text…')
    const uploadFile = new File([file], file.name, { type: mimeTypes[extension] })
    const formData = new FormData()
    formData.append('file', uploadFile, uploadFile.name)
    if (matter) formData.append('matter_id', matter)

    try {
      const result = await apiRequest<DocumentUploadResponse>('/api/v1/documents/upload', {
        method: 'POST',
        body: formData,
      })
      setSourceText(result.extracted_text)
      setTranslation(null)
      showNotice(
        result.matter_id
          ? `${result.message} Matter reference: ${result.matter_id}.`
          : result.message,
        'success',
      )
    } catch (error) {
      showNotice(getErrorMessage(error), 'error')
    } finally {
      setUploading(false)
      if (fileInputRef.current) fileInputRef.current.value = ''
    }
  }

  const onFileChange = (event: ChangeEvent<HTMLInputElement>) => {
    void uploadDocument(event.target.files?.[0])
  }

  const onDrop = (event: DragEvent<HTMLDivElement>) => {
    event.preventDefault()
    void uploadDocument(event.dataTransfer.files[0])
  }

  const handleGetHistoryItem = async (translationId: string) => {
    try {
      const result = await apiRequest<TranslationHistoryItem>(
        `/api/v1/translations/history/${encodeURIComponent(translationId)}`,
      )
      setHistoryDetail(result)
      setOpenHistoryMenuId(null)
    } catch (error) {
      showNotice(getErrorMessage(error), 'error')
    }
  }

  const handleDeleteHistoryItem = async (translationId: string) => {
    try {
      const result = await apiRequest<MessageResponse>(
        `/api/v1/translations/history/${encodeURIComponent(translationId)}`,
        { method: 'DELETE' },
      )
      setOpenHistoryMenuId(null)
      if (historyDetail?.id === translationId) setHistoryDetail(null)
      setHistoryLoading(true)
      await loadHistory(historyLimit)
      showNotice(result.message, 'success')
    } catch (error) {
      showNotice(getErrorMessage(error), 'error')
    }
  }

  const toggleHistoryLimit = () => {
    setHistoryDetail(null)
    setHistoryLimit((current) => current === 20 ? 100 : 20)
  }

  return (
    <div className="language-transform-page app-shell">
      <main className="main-content">
        <section className="hero-section">
          <CourthouseIllustration />
          <div className="hero-copy">
            <div className="hero-title-row">
              <div className="transform-logo">L</div>
              <div>
                <h1>Language Transform</h1>
                <h2>Legal Translation, Made Simple.</h2>
              </div>
            </div>
            <p className="hero-description">
              Translate legal documents and everyday text across languages while preserving meaning and legal context.
            </p>
          </div>
        </section>

        <section className="workspace-card" aria-label="Translation workspace">
          <div className="selection-row">
            <div className="document-source-control">
              <label htmlFor="transform-document-source">Document source</label>
              <div className="select-wrap">
                <select id="transform-document-source" value={documentSource} onChange={(event) => {
                  setDocumentSource(event.target.value as 'upload' | 'vault' | 'private')
                  setTranslation(null)
                }}>
                  <option value="upload">Upload Document</option>
                  <option value="vault">Vault</option>
                  <option value="private">Private Vault</option>
                </select>
                <Icon name="chevron" size={15} />
              </div>
            </div>
            <div className="matter-select">
              <label htmlFor="matter-select"><Icon name="workspace" size={19} />Select Matter (Optional)</label>
              <div className="select-wrap matter-control">
                <span className="select-leading">⚖</span>
                <select
                  id="matter-select"
                  value={matter}
                  onChange={(event) => {
                    setMatter(event.target.value)
                    onMatterChange?.(event.target.value)
                    setTranslation(null)
                    setDocumentTranslations([])
                  }}
                >
                  <option value="">Select a matter...</option>
                  {(matterOptions ?? matters).map((option) => (
                    <option value={option.id} key={option.id}>{option.name}</option>
                  ))}
                </select>
                <Icon name="chevron" size={15} />
              </div>
            </div>
            {documentSource === 'upload' && <div className="document-upload-control">
              <label htmlFor="transform-document-upload">Document</label>
              <input
                id="transform-document-upload"
                ref={fileInputRef}
                type="file"
                accept=".pdf,.docx,.txt,application/pdf,application/vnd.openxmlformats-officedocument.wordprocessingml.document,text/plain"
                onChange={onFileChange}
                disabled={uploading}
                hidden
              />
              <button
                className="upload-document-button"
                type="button"
                disabled={uploading}
                onClick={() => fileInputRef.current?.click()}
              >
                <Icon name="file" size={18} />
                {uploading ? 'Uploading…' : 'Upload Document'}
              </button>
            </div>}
            <div className="language-control">
              <label htmlFor="source-language">Translate from</label>
              <div className="select-wrap">
                <Icon name="globe" size={17} />
                <select
                  id="source-language"
                  value={sourceLanguage}
                  disabled={languagesLoading}
                  onChange={(event) => {
                    const next = event.target.value
                    if (next !== 'auto' && next === targetLanguage) return
                    setSourceLanguage(next)
                    setDocumentTranslations([])
                    setTranslation(null)
                  }}
                >
                  <option value="auto">Auto Detect</option>
                  {languages.map((language) => (
                    <option value={language.code} key={language.code}>{language.name}</option>
                  ))}
                </select>
                <Icon name="chevron" size={15} />
              </div>
            </div>
            <div className="language-control engine-control">
              <label htmlFor="translation-engine">Translation Engine</label>
              <div className="select-wrap">
                <Icon name="globe" size={17} />
                <select
                  id="translation-engine"
                  value={engine}
                  onChange={(event) => {
                    setEngine(event.target.value as TranslationEngine)
                    setDocumentTranslations([])
                    setTranslation(null)
                  }}
                >
                  <option value="indictrans2">IndicTrans2</option>
                  <option value="libretranslate">LibreTranslate</option>
                </select>
                <Icon name="chevron" size={15} />
              </div>
            </div>
            <button className="swap-button" onClick={handleSwap} aria-label="Swap languages" disabled={sourceLanguage === 'auto' || languagesLoading}>
              <Icon name="swap" size={21} />
            </button>
            <div className="language-control">
              <label htmlFor="target-language">Translate to</label>
              <div className="select-wrap">
                <Icon name="globe" size={17} />
                <select
                  id="target-language"
                  value={targetLanguage}
                  disabled={languagesLoading}
                  onChange={(event) => {
                    if (event.target.value === sourceLanguage) return
                    setTargetLanguage(event.target.value)
                    setDocumentTranslations([])
                    setTranslation(null)
                  }}
                >
                  {languages.map((language) => (
                    <option value={language.code} key={language.code}>{language.name}</option>
                  ))}
                </select>
                <Icon name="chevron" size={15} />
              </div>
            </div>
          </div>

          {engine === 'indictrans2' && sourceLanguage === 'auto' && (
            <p className="engine-hint" role="note">
              Choose a source language for IndicTrans2. Auto Detect is available with LibreTranslate.
            </p>
          )}

          {documentSource !== 'upload' && (
            <section className="transform-document-browser" aria-label={`${documentSource === 'vault' ? 'Vault' : 'Private Vault'} documents`}>
              <div className="transform-document-browser-heading">
                <strong>{documentSource === 'vault' ? 'Vault documents' : 'Private Vault documents'}</strong>
                <span>{selectedDocumentIds.length} selected</span>
              </div>
              {(documentSource === 'vault' ? vaultDocuments : privateDocuments).length === 0 ? (
                <p>No documents available. {documentSource === 'private' ? 'Check that your Private Vault is unlocked.' : ''}</p>
              ) : (documentSource === 'vault' ? vaultDocuments : privateDocuments).map((doc) => (
                <label className="transform-document-option" key={doc.id}>
                  <input type="checkbox" checked={selectedDocumentIds.includes(doc.id)} onChange={(event) => {
                    setSelectedDocumentIds((current) => event.target.checked ? [...current, doc.id] : current.filter((id) => id !== doc.id))
                    setDocumentTranslations([])
                  }} />
                  <Icon name="file" size={16} />
                  <span>{doc.title}</span>
                </label>
              ))}
            </section>
          )}

          <div className="translation-panels">
            <section className="source-panel panel">
              <div
                className="source-entry"
                onDragOver={(event) => event.preventDefault()}
                onDrop={onDrop}
              >
                <textarea
                  className="source-textarea"
                  value={sourceText}
                  onChange={(event) => setSourceText(event.target.value)}
                  placeholder="Enter text to translate..."
                  aria-label="Text to translate"
                />
                {selectedFile && (
                  <div className="selected-file-chip">
                    <Icon name="file" size={14} />
                    <span title={selectedFile.name}>{selectedFile.name}</span>
                    <button type="button" aria-label="Remove selected document" onClick={handleClear}>
                      <Icon name="close" size={13} />
                    </button>
                  </div>
                )}
                <div className="input-tools">
                  <button
                    className={`input-tool${isRecording ? ' recording' : ''}`}
                    type="button"
                    aria-label={isRecording ? 'Stop speech input' : 'Start speech input'}
                    title={isRecording ? 'Stop recording' : 'Speak to enter text'}
                    onClick={startRecording}
                  >
                    <Icon name="mic" size={17} />
                  </button>
                </div>
              </div>
              <div className="source-footer">
                <span className="recording-status" aria-live="polite">{isRecording ? 'Listening…' : ''}</span>
                <div className="source-footer-actions">
                  <span>{sourceText.length} characters</span>
                  <button onClick={handleClear}><Icon name="trash" size={15} />Clear</button>
                </div>
              </div>
            </section>

            <section className="result-panel panel">
              <div className="result-heading">
                <h3><Icon name="sparkle" size={20} />Translation Result</h3>
                <div>
                  <button className="small-action" onClick={() => void copyText(translatedText)} disabled={!translatedText || translationLoading}>
                    <Icon name="copy" size={16} />Copy
                  </button>
                  <button className="small-action" onClick={() => downloadText(translatedText, 'translation.txt')} disabled={!translatedText || translationLoading}>
                    <Icon name="download" size={17} />Download
                  </button>
                  {documentTranslations.length > 0 && <button className="small-action" onClick={() => void saveTranslatedDocuments()} disabled={uploading}>
                    <Icon name="file" size={16} />{uploading ? 'Saving…' : `Save to ${documentSource === 'vault' ? 'Vault' : 'Private Vault'}`}
                  </button>}
                </div>
              </div>
              <div className="result-content">
                {translatedText ? (
                  <p>{translatedText}</p>
                ) : (
                  <div className="empty-state">
                    <div className="translation-symbols"><span>A</span><Icon name="swap" size={27} /><span>अ</span></div>
                    <p>Your translation will appear here...</p>
                  </div>
                )}
              </div>
              <div className="result-footer">{translatedText.length} characters</div>
            </section>
          </div>

          <div className="workspace-bottom">
            <div className="info-bar">
              <span><Icon name="shield" size={17} />Your data is secure and private.</span>
              <i />
              <span><Icon name="sparkle" size={17} />Fast &amp; Accurate Translation.</span>
              <i />
              <span><Icon name="shield" size={17} />Built for Legal Professionals</span>
            </div>
            <button type="button" className="translate-button" onClick={() => void handleTranslate()} disabled={translationLoading || (documentSource === 'upload' ? !sourceText.trim() : selectedDocumentIds.length === 0)} aria-busy={translationLoading}>
              <Icon name="sparkle" size={18} />
              {translationLoading ? 'Translating…' : 'Translate Now'}
              {!translationLoading && <Icon name="arrow" size={18} />}
            </button>
          </div>
          {statusMessage && (
            <div className={`status-message ${statusKind}`} role={statusKind === 'error' ? 'alert' : 'status'}>
              <span>{statusMessage}</span>
              <button onClick={() => setStatusMessage('')} aria-label="Dismiss message"><Icon name="close" size={14} /></button>
            </div>
          )}
        </section>

        <section className="recent-card">
          <header className="recent-header">
            <h2><Icon name="clock" size={22} />Recent Translations</h2>
            {historyTotal > 20 && (
              <button
                onClick={() => {
                  setHistoryLoading(true)
                  toggleHistoryLimit()
                }}
                disabled={historyLoading}
              >
                {historyLimit > 20 ? 'Show Recent' : 'View All'} <Icon name="arrow" size={15} />
              </button>
            )}
          </header>
          {historyError && (
            <div className="history-error" role="alert">
              <span>{historyError}</span>
              <button
                onClick={() => {
                  setHistoryLoading(true)
                  setHistoryError('')
                  void loadHistory(historyLimit)
                }}
                disabled={historyLoading}
              >Retry</button>
            </div>
          )}
          <div className="recent-list">
            {historyLoading ? (
              <p className="history-empty">Loading recent translations…</p>
            ) : recentTranslations.length === 0 ? (
              !historyError && <p className="history-empty">No recent translations yet.</p>
            ) : recentTranslations.map((item) => (
              <article className="recent-item" key={item.id}>
                <div className={`recent-row${item.matter_id ? ' has-matter' : ''}`}>
                  <Icon name="file" size={22} />
                  <div className="recent-language">
                    <strong>
                      {formatLanguage(item.source_language, languages)} → {formatLanguage(item.target_language, languages)}
                    </strong>
                    <span>{formatDate(item.created_at)}</span>
                  </div>
                  <p className="recent-preview" title={item.source_text}>
                    {item.source_text.length > 64 ? `${item.source_text.slice(0, 64)}…` : item.source_text}
                  </p>
                  {item.matter_id && (
                    <span className="recent-matter"><span>⚖</span>Matter: {item.matter_id}</span>
                  )}
                  <div className="recent-actions">
                    <button
                      aria-label="Copy translation"
                      title="Copy translation"
                      onClick={() => void copyText(item.translated_text)}
                    ><Icon name="copy" size={18} /></button>
                    <button
                      aria-label="Download translation"
                      title="Download translation"
                      onClick={() => downloadText(item.translated_text, `translation-${item.id}.txt`)}
                    ><Icon name="download" size={18} /></button>
                    <button
                      aria-label="More translation options"
                      title="More options"
                      aria-expanded={openHistoryMenuId === item.id}
                      onClick={() => setOpenHistoryMenuId(openHistoryMenuId === item.id ? null : item.id)}
                    ><Icon name="more" size={19} /></button>
                  </div>
                  {openHistoryMenuId === item.id && (
                    <div className="history-menu">
                      <button onClick={() => void handleGetHistoryItem(item.id)}>View details</button>
                      <button onClick={() => void handleDeleteHistoryItem(item.id)}>Delete translation</button>
                    </div>
                  )}
                </div>
                {historyDetail?.id === item.id && (
                  <div className="history-detail">
                    <div><strong>Source text</strong><p>{historyDetail.source_text}</p></div>
                    <div><strong>Translated text</strong><p>{historyDetail.translated_text}</p></div>
                  </div>
                )}
              </article>
            ))}
          </div>
        </section>
      </main>
    </div>
  )
}

export default App
