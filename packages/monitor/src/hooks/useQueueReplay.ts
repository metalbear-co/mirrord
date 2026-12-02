import {
  useCallback,
  useEffect,
  useRef,
  useState,
  useSyncExternalStore,
} from 'react'
import { api } from '../api'
import type { KeptQueueMessage } from '../types'

const POLL_INTERVAL_MS = 2500
const FAILED_POLL_INTERVAL_MS = 15000

export interface UseQueueReplay {
  messages: KeptQueueMessage[]
  /** Why loading the messages failed, for example that the operator doesn't keep them. */
  loadError: string | null
  /** The message being published again, if any. */
  sendingId: number | null
  sendError: { id: number; detail: string } | null
  send: (id: number) => Promise<void>
}

/**
 * The message that each session publishes again, by session id. Kept outside the hook, so that a
 * publish that still runs when its session is shown again keeps the other publishes off.
 */
const publishing = new Map<string, number>()
const publishingListeners = new Set<() => void>()

function setPublishing(sessionId: string, id: number | null) {
  if (id === null) publishing.delete(sessionId)
  else publishing.set(sessionId, id)
  publishingListeners.forEach((listener) => {
    listener()
  })
}

function subscribePublishing(listener: () => void) {
  publishingListeners.add(listener)
  return () => {
    publishingListeners.delete(listener)
  }
}

function message(err: unknown): string {
  return err instanceof Error ? err.message : String(err)
}

/**
 * Lists the queue messages that the operator kept for a session and publishes them again.
 * Fetches only while `active`.
 */
export function useQueueReplay(
  sessionId: string,
  active: boolean,
): UseQueueReplay {
  const [messages, setMessages] = useState<KeptQueueMessage[]>([])
  const [loadError, setLoadError] = useState<string | null>(null)
  const [sendError, setSendError] = useState<{
    id: number
    detail: string
  } | null>(null)

  // Counts the session switches, so that an answer for a session that was left, even one that
  // is shown again, changes nothing.
  const visitRef = useRef(0)
  // Orders the list fetches, so that a list that a poll fetched before a publish doesn't replace
  // the one fetched after it.
  const fetchCountRef = useRef(0)
  const appliedFetchRef = useRef(0)

  const shownRef = useRef('')

  useEffect(() => {
    visitRef.current += 1
    shownRef.current = ''
    setMessages([])
    setLoadError(null)
    setSendError(null)
  }, [sessionId])

  const load = useCallback(async (): Promise<boolean> => {
    const visit = visitRef.current
    fetchCountRef.current += 1
    const fetchNumber = fetchCountRef.current
    const outdated = () =>
      visitRef.current !== visit || appliedFetchRef.current > fetchNumber

    try {
      const listed = await api.listQueueMessages(sessionId)
      if (outdated()) return true
      appliedFetchRef.current = fetchNumber
      const json = JSON.stringify(listed)
      if (json !== shownRef.current) {
        shownRef.current = json
        setMessages(listed)
      }
      setLoadError(null)
      return true
    } catch (err) {
      if (outdated()) return true
      appliedFetchRef.current = fetchNumber
      setLoadError(message(err))
      return false
    }
  }, [sessionId])

  useEffect(() => {
    if (!active) return
    let stopped = false
    let timer: ReturnType<typeof setTimeout> | undefined

    const poll = async () => {
      const ok = document.hidden ? true : await load()
      if (stopped) return
      timer = setTimeout(
        () => void poll(),
        ok ? POLL_INTERVAL_MS : FAILED_POLL_INTERVAL_MS,
      )
    }
    void poll()

    return () => {
      stopped = true
      clearTimeout(timer)
    }
  }, [active, load])

  const send = useCallback(
    async (id: number) => {
      if (publishing.has(sessionId)) return
      const visit = visitRef.current
      const left = () => visitRef.current !== visit
      setPublishing(sessionId, id)
      setSendError(null)
      try {
        await api.replayQueueMessage(sessionId, id)
        if (left()) return
        await load()
      } catch (err) {
        if (left()) return
        setSendError({ id, detail: message(err) })
      } finally {
        setPublishing(sessionId, null)
      }
    },
    [sessionId, load],
  )

  const sendingId = useSyncExternalStore(
    subscribePublishing,
    () => publishing.get(sessionId) ?? null,
  )

  return { messages, loadError, sendingId, sendError, send }
}
