type CloudProviderId = 'google' | 'microsoft' | 'dropbox'

export default function CloudProviderLogo({
  providerId,
  className = 'h-8 w-8',
}: {
  providerId: string
  className?: string
}) {
  const provider: CloudProviderId | null =
    providerId === 'google' || providerId === 'microsoft' || providerId === 'dropbox'
      ? providerId
      : null
  if (!provider) return null
  const label = provider === 'google' ? 'Google Drive' : provider === 'microsoft' ? 'OneDrive' : 'Dropbox'

  return (
    <svg
      role="img"
      aria-label={label}
      viewBox="0 0 24 24"
      className={`shrink-0 ${className}`}
      fill="none"
      xmlns="http://www.w3.org/2000/svg"
    >
      {provider === 'google' && (
        <>
          <path d="M8.2 2.5h7.6L24 16.7h-7.6L8.2 2.5Z" fill="#00832D" />
          <path d="M8.2 2.5 0 16.7l3.8 6.6 8.2-14.2-3.8-6.6Z" fill="#0066DA" />
          <path d="M3.8 23.3h16.4l3.8-6.6H7.6l-3.8 6.6Z" fill="#FFBA00" />
          <path d="m12 9.1 4.4 7.6H7.6L12 9.1Z" fill="white" fillOpacity=".92" />
        </>
      )}
      {provider === 'microsoft' && (
        <path
          d="M7.1 18.5h11.5a4.2 4.2 0 0 0 .4-8.4 6.2 6.2 0 0 0-11.8-1.6 5 5 0 0 0-.1 10Z"
          fill="#0078D4"
        />
      )}
      {provider === 'dropbox' && (
        <>
          <path d="m7.3 2.5 4.7 3.1-4.7 3.1-4.7-3.1 4.7-3.1Z" fill="#0061FF" />
          <path d="m16.7 2.5 4.7 3.1-4.7 3.1L12 5.6l4.7-3.1Z" fill="#0061FF" />
          <path d="m7.3 8.8 4.7 3.1-4.7 3.1-4.7-3.1 4.7-3.1Z" fill="#0061FF" />
          <path d="m16.7 8.8 4.7 3.1-4.7 3.1-4.7-3.1 4.7-3.1Z" fill="#0061FF" />
          <path d="m12 15.1 4.7 3.1-4.7 3.1-4.7-3.1 4.7-3.1Z" fill="#0061FF" />
        </>
      )}
    </svg>
  )
}
