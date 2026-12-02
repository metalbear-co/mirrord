export const strings = {
  common: {
    period: '.',
  },
  app: {
    title: 'mirrord',
    subtitle: 'Session Monitor',
    connected: 'Connected',
    disconnected: 'Disconnected',
    themeLight: 'Switch to light mode',
    themeDark: 'Switch to dark mode',
    settings: 'Settings',
    runningAs: 'Running as',
    searchPlaceholder: 'Search',
    emptyTitle: 'Select a session to get started',
    emptyBody:
      'Choose a session from the sidebar to see live activity, configuration, and intercepted traffic',
  },
  events: {
    waiting: 'Waiting for events...',
    clear: 'Clear events',
    search: 'Search events (Ctrl+F)',
    searchPlaceholder: 'Filter events...',
    countSuffix: 'events',
    noFilterMatch: 'No events match the current filter.',
    all: 'All Events',
    incoming: 'Incoming',
    outgoing: 'Outgoing',
    dns: 'DNS',
    fileOps: 'File Ops',
    unknownPath: '?',
    labels: {
      file: 'File',
      dns: 'DNS',
      http: 'HTTP',
      out: 'Out',
      info: 'Info',
    },
  },
  subscribeEvents: {
    allTypes: 'All types',
    time: 'Time',
    sessionKey: 'Session key',
    type: 'Type',
    source: 'Source',
    status: 'Status',
    emptyCell: '—',
    operatorUnreachable:
      "Can't read the operator in this context. Pick another in the header.",
    operatorUnsupported: (installed: string, required: string) =>
      installed === ''
        ? `This operator is too old to show events here. Upgrade to ${required} or newer.`
        : `This operator is ${installed}. Showing events here needs ${required} or newer.`,
    sortNewestFirst: 'Sort oldest first',
    sortOldestFirst: 'Sort newest first',
    filterPlaceholder: 'Filter by session key, namespace, target or source',
    namespace: 'Namespace',
    target: 'Target',
    routingConsumed: 'Consumed',
    routingFiltered: 'Filtered',
    routingBoth: 'Consumed + filtered',
    shownSuffix: 'shown',
    routingHint:
      'Filtered messages are the ones no session filter took; asking for them makes the operator report them',
  },
  sidebar: {
    countSingular: 'session',
    countPlural: 'sessions',
    showSidebar: 'Show sidebar',
    hideSidebar: 'Hide sidebar',
    killAllTooltip: 'Stop all sessions',
    killAllTitle: 'Stop all sessions?',
    killAllDescription: (count: number) =>
      `This will end ${count} active mirrord ${count === 1 ? 'session' : 'sessions'}. This action cannot be undone.`,
    killAllButton: 'Stop all',
    cancel: 'Cancel',
    emptyTitle: 'No active sessions',
    emptyBody: 'Start mirrord to see sessions here',
    noSearchMatch: 'No sessions match your search.',
    clusterSide: 'Cluster-side',
    operatorError: 'Could not reach the mirrord UI server',
    kubernetesError: 'Kubernetes access failed',
    connecting: 'Connecting to operator…',
    reconnecting: 'Reconnecting to operator…',
    showingYours: 'Showing only your sessions.',
    connectOperator: 'Connect operator →',
    zeroSessions: '0 sessions · operator not connected',
    cloud: 'MetalBear Cloud',
    cloudEmpty: 'No sessions in your organization right now.',
    cloudError: 'Could not list MetalBear Cloud sessions',
    cloudWaiting: 'waiting for agent',
  },
  cloudOverview: {
    title: 'MetalBear Cloud',
    body: "Your organization's sessions show in the sidebar while they run. Start one with mirrord exec.",
  },
  kubernetesAccess: {
    title: 'Kubernetes access was lost',
    help: 'Check your Kubernetes credentials. You may need to re-authenticate. mirrord will retry automatically.',
  },
  session: {
    kill: 'Stop session',
    operator: 'Operator',
    direct: 'Direct',
    overview: 'Overview',
    eventsTab: 'Events',
    configTab: 'Config',
    chaosTab: 'Chaos',
    replayTab: 'Replay',
    copyConfig: 'Copy config',
    sectionSession: 'Session',
    sectionPorts: 'Port Subscriptions',
    sectionProcesses: 'Processes',
    noPorts: 'No port subscriptions',
    fieldTarget: 'Target',
    fieldSessionId: 'Session ID',
    fieldVersion: 'Version',
    fieldKey: 'Key',
    columnName: 'Name',
    columnPid: 'PID',
    unknownProcess: 'unknown',
    processSingular: 'process',
    processPlural: 'processes',
    portSingular: 'port',
    portPlural: 'ports',
    eventsLabel: 'events',
  },
  badges: {
    joined: 'JOINED',
    preview: 'PREVIEW',
  },
  operatorDetail: {
    operatorBadge: 'operator',
    previewBadge: 'preview',
    readOnly: 'read-only',
  },
  previewDetail: {
    image: 'Image',
    clusters: 'Clusters',
    logsHeading: 'Pod output',
    loadLogs: 'Load',
    reloadLogs: 'Reload',
    loadingLogs: 'Loading\u2026',
    logsNotLoaded: 'Not loaded.',
    noLogs: 'Nothing printed.',
    logsUnavailable:
      "Couldn't read the pods \u2014 the operator may be older than the logs route.",
    gone: 'This preview environment is no longer in the cluster.',
    unavailable:
      "Couldn't read the preview from the operator \u2014 it may not serve preview details.",
  },
  namespacePicker: {
    namespace: 'Namespace',
    listError: "Couldn't list namespaces — type one to use it.",
  },
  emptyState: {
    title: 'No sessions yet',
    body: "Start a mirrord session and it'll appear here. Pick something below to get going, or join a teammate's session from the right-side extension.",
    runSession: 'Run a session',
    runSessionDesc:
      'Targets a deployment, runs your local process in its context. Drop this into a terminal.',
    previewEnv: 'Spin up a preview env',
    previewEnvDesc:
      'Spawns a long-lived preview pod from your image, shareable with teammates via a header key.',
    footer:
      'Sessions started anywhere on this machine, plus teammate sessions from the operator, show up automatically.',
  },
  errorBoundary: {
    title: 'Session Monitor crashed.',
    body: 'Please reload the page.',
  },
  funnel: {
    badge: 'mirrord for Teams',
    headline1: 'See what your team is mirroring,',
    headline2: 'and a lot more',
    body: 'Install the mirrord operator on your cluster to unlock preview environments, queue splitting, DB branching, and platform-level policies. Plus everything we ship next.',
    connect: 'Connect operator',
    whatUnlocks: 'What unlocks →',
  },
  settings: {
    description:
      'Preferences for this browser. Stored locally and never sent anywhere.',
    appearance: 'Appearance',
    appearanceHint: 'Match your OS, or pick a fixed theme.',
    analytics: 'Anonymous usage analytics',
    analyticsHint:
      'Click + scroll behavior only. No paths, hosts, headers, or bodies.',
  },
  operatorWizard: {
    title: 'Connect the mirrord operator',
    subtitle: 'Three steps, about 2 minutes.',
    iAlreadyHaveKey: 'I already have a key →',
    iveInstalledIt: "I've installed it →",
    done: 'Done',
    back: '← Back',
    copy: 'Copy',
    copied: 'Copied',
    openApp: 'Open app.metalbear.com',
    signupTitle: 'Sign up at app.metalbear.com',
    signupBody:
      'Create an account to get a license key. Your key activates the operator on any cluster you run mirrord against. 14-day trial, no card required.',
    bulletQueue: 'Queue splitting (SQS, Kafka, RabbitMQ)',
    bulletDb: 'Database branching (Postgres, MySQL, Mongo)',
    bulletPolicy: 'MirrordPolicy CRDs for platform guardrails',
    checkmark: '✓',
    installTitle: 'Install on your cluster',
    installBodyPrefix: 'Run these against your current kube context. Replace',
    yourKeyPlaceholder: '<YOUR_KEY>',
    installBodySuffix: ' with the license from step 1.',
    preferIac: 'Prefer Terraform or Argo CD?',
    installDocsLink: 'See the operator install docs',
    verifyTitle: 'Verify connection',
    verifyBody:
      'mirrord ui will detect the operator on your kube context. This usually takes a few seconds after install.',
    stuck: 'Stuck?',
    troubleshootingLink: 'Troubleshooting guide',
  },
  joinBar: {
    legacyExtensionPrefix:
      "Browser extension is installed but doesn't support one-click join yet. Open the extension popup and click Join on key",
    legacyExtensionSuffix: ', or update the extension.',
    installPrefix: 'Install the',
    extensionLink: 'mirrord browser extension',
    installSuffix:
      "to inject this session's matching header into your browser traffic and ride along.",
    install: 'Install',
    leave: 'Leave',
    joinedTitle: "You're joined.",
    joinedBody:
      "Outgoing browser requests now carry this session's matching header.",
    joinPrompt: 'Join this session to route your browser traffic through',
    joinPromptSuffix: '— the extension will inject the matching header.',
    currentlyJoinedPrefix: 'Currently joined to',
    currentlyJoinedSuffix: '; joining here will switch you over.',
  },
  replay: {
    loadFailed: "Couldn't load the requests of this session.",
    emptyTitle: 'No requests yet',
    emptyHint:
      'The session keeps the HTTP requests it steals or mirrors. Send one to your target, then replay it here after each code change.',
    unsupportedTitle: 'Not available in this session',
    unsupportedHint:
      "This session was started by a mirrord version that doesn't keep requests. Start a new session to replay its requests.",
    footerNote:
      'The session keeps its latest 100 requests in memory on your machine, until it ends.',
    backToList: 'All requests',
    receivedLine: (time: string, mode: string, port: number) =>
      `Received ${time} \u00b7 ${mode} \u00b7 port ${port}`,
    replay: 'Replay',
    replayAgain: 'Replay again',
    replayHint:
      'Sent straight to your local application. Calls it makes still reach the cluster.',
    otherReplayWaits:
      'Another replay still waits for your application. Only one can wait at a time.',
    cantReplay: (reason: string) => `Can't be replayed: ${reason}.`,
    notReplayable: (reason: string) => {
      switch (reason) {
        case 'upgraded':
          return 'it upgraded the connection'
        case 'body_too_large':
          return 'its body is larger than the session keeps'
        case 'body_incomplete':
          return "the session doesn't have its whole body"
        default:
          return "of a reason that this version of mirrord doesn't know"
      }
    },
    replayFailed: (detail: string) => `Replay failed: ${detail}`,
    loadingRequest: 'Loading the request\u2026',
    requestFailed: (detail: string) => `Couldn't load the request: ${detail}`,
    refreshFailed: "Couldn't refresh the request. It may have changed.",
    request: 'Request',
    headersLabel: (count: number) => `Headers (${count})`,
    bodyLabel: 'Body',
    emptyBody: 'No body.',
    truncated: 'Only the start of the body is shown.',
    noBodyInTime: 'No body arrived in time.',
    responses: 'Responses',
    original: 'Original',
    noStatus: '-',
    replayRun: (number: number) => `Replay ${number}`,
    responseOf: (number: number) => `Response to replay ${number}`,
    duration: (ms: number) => `${ms} ms`,
    queue: {
      title: 'Queue messages',
      empty:
        'No queue messages yet. The operator keeps the SQS and Kafka messages that it routes to this session for an hour.',
      loadFailed: (detail: string) =>
        `Couldn't load the queue messages: ${detail}`,
      replay: 'Publish again',
      replayHint:
        "Publish again sends a message to this session's queue once more, so your application consumes it again.",
      replayFailed: (detail: string) => `Publishing failed: ${detail}`,
      cantReplay: (reason: string) => `Can't be published again: ${reason}.`,
      size: (bytes: number) => `${bytes} B`,
    },
  },
  chaos: {
    tab: 'Chaos',
    newRule: 'New rule',
    loadFailed: "Couldn't load chaos rules for this session.",
    actionFailed: (detail: string) => `Rule change failed: ${detail}`,
    armedSummary: (count: number, hits: string) =>
      `${count} armed \u00b7 ${hits} hits`,
    disarmAll: 'Disarm all',
    hitsLabel: 'hits',
    edit: 'Edit rule',
    delete: 'Delete rule',
    armToggle: 'Arm or pause rule',
    metaSeparator: '\u2002\u00b7\u2002',
    latencyLabel: 'latency',
    latencyRead: (ms: number) => `read +${ms}ms`,
    latencyWrite: (ms: number) => `write +${ms}ms`,
    latencyJitter: (ms: number) => `\u00b1${ms}ms`,
    errorReset: 'connection reset',
    errorTimedOut: 'timed out',
    errorRefused: 'connection refused',
    pctOf: (pct: number) => `${pct}%`,
    prioOf: (prio: number) => `prio ${prio}`,
    formTitleCreate: 'New rule',
    formTitleEdit: 'Edit rule',
    formCtaCreate: 'Arm rule',
    formCtaEdit: 'Save',
    cancel: 'Cancel',
    fieldUpstream: 'Upstream \u00b7 the TCP host (and optional port) to break',
    upstreamPlaceholder: 'host:port',
    upstreamRequired: 'Upstream is required.',
    seenThisSession: 'Seen in this session:',
    fieldRuleType: 'Rule type',
    typeTcpTitle: 'Outgoing TCP',
    typeTcpDesc:
      'Add latency, reset, timeout or refuse connections to any upstream host.',
    typeFsTitle: 'File System',
    typeFsDesc: 'Fail or delay file reads and writes.',
    comingSoon: 'Coming soon',
    fieldEffect: 'Effect',
    effectLatency: 'Latency',
    effectReset: 'Reset',
    effectTimeout: 'Timeout',
    effectRefuse: 'Refuse',
    unitReadMs: 'read ms',
    unitWriteMs: 'write ms',
    unitJitter: '\u00b1jitter',
    latencyValidation: 'Set at least one of read or write latency.',
    fieldTraffic: 'How much traffic',
    trafficHint: (pct: number): string => {
      const half = 100 / 2
      if (pct >= 100) return 'Every connection to this host.'
      if (pct <= 0) return 'Rule is armed but affects nothing.'
      const n = Math.round(100 / pct)
      if (pct >= half)
        return `\u2248 every ${n}${n === 2 ? 'nd' : 'th'} connection, chosen at random.`
      return `\u2248 1 in ${n} connections, chosen at random.`
    },
    namePlaceholder: 'Name (optional)',
    unitPrio: 'prio',
    emptyTitle: 'No chaos rules',
    emptyBody:
      'Inject latency or connection failures into the outgoing traffic of this session. Rules affect only your session and are removed when it ends.',
    emptyHint:
      'You can also create a rule from any outgoing event in the stream.',
    footerNote:
      'Rules are scoped to this session \u00b7 TCP faults supported today \u00b7',
    popoverTitle: 'Break',
    popoverScope: "Your session's outgoing TCP only. The cluster is untouched.",
    popoverAddLatency: 'Add latency',
    popoverReset: 'Reset',
    popoverRefuse: 'Refuse',
    unitMsRead: 'ms read',
    unitPctTraffic: '% traffic',
    popoverMore: 'More options',
    popoverArm: 'Arm rule',
    breakThis: 'Break this\u2026',
    affectedFilter: 'Affected',
    headerChip: (count: number, hits: string) =>
      `CHAOS \u00b7 ${count} armed \u00b7 ${hits} hits`,
    requestTypeButton: 'Request a fault type',
    requestTypeDialogTitle: 'Request a fault type',
    requestTypeDialogDescription:
      "Tell us what kind of chaos rule you'd like to see.",
    requestTypePlaceholder: 'e.g. HTTP fault injection, DB query errors\u2026',
    requestTypeSubmit: 'Send',
    requestTypeSent: "Thanks! We've noted your request.",
  },
} as const
