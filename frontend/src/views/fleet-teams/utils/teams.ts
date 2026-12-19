import type {
  FleetTeamAccount,
  FleetTeamAuthTerminal,
  FleetTeamBanEvidence,
  FleetTeamChild,
  FleetTeamGatewayAccount,
  FleetTeamGatewayRelease,
  FleetTeamJob,
  FleetTeamMembership,
  FleetTeamMemberTarget,
  FleetTeamMother,
  FleetTeamRsReauth,
  FleetTeamTeam,
} from '@/api'

export const statusLabels = {
  online: 'fleetTeams.memberStatus.normal',
  offline: 'fleetTeams.status.offline',
  unconfigured: 'fleetTeams.status.unconfigured',
  login_required: 'fleetTeams.status.loginRequired',
  banned: 'fleetTeams.status.banned',
  unlinked: 'fleetTeams.memberStatus.unlinked',
  unverified: 'fleetTeams.memberStatus.unverified',
  review: 'fleetTeams.status.authorizationReview',
  mismatch: 'fleetTeams.memberStatus.mismatch',
  otherWorkspace: 'fleetTeams.memberStatus.otherWorkspace',
  freePool: 'fleetTeams.memberStatus.freePool',
  image: 'fleetTeams.memberStatus.image',
  credential_error: 'fleetTeams.gateway.credentialError',
  identity: 'accounts.fields.identityUnconfirmed',
  upstream_missing: 'accounts.fields.upstreamNotFound',
  disabled: 'fleetTeams.memberStatus.disabled',
  paused: 'accounts.quotaSettings.badge',
  cooldown: 'fleetTeams.memberStatus.cooldown',
  quota_review: 'fleetTeams.memberStatus.quotaReview',
  exhausted: 'fleetTeams.memberStatus.exhausted',
} as const

type AccountKind = keyof typeof statusLabels

export const spaceLabels = {
  allBanned: 'fleetTeams.status.allBanned',
  unavailable: 'fleetTeams.status.managementInvalid',
  syncFailed: 'fleetTeams.status.syncFailed',
  attention: 'fleetTeams.status.attention',
  managed: 'fleetTeams.status.adminReady',
  normal: 'fleetTeams.memberStatus.normal',
  unconfigured: 'fleetTeams.status.unconfigured',
} as const

export type FleetTeamStatusKind = keyof typeof spaceLabels

export interface FleetTeamMemberView {
  key: string
  account: FleetTeamAccount
  localChild: FleetTeamChild | null
  childId: string | null
  memberId: string | null
  email: string
  name: string
  role: 'owner' | 'member'
  seatType: string | null
  joinedAt: string | null
  quotaLocal: boolean
  isMother: boolean
  quota5h: number | null
  quota7d: number | null
  status: string
  banned: boolean
  accountKind: AccountKind | null
  banReason?: string | null
  bannedAt?: string | null
  banConfirmedAt?: string | null
  banEvidence?: FleetTeamBanEvidence | null
  pendingInvite: boolean
  fixedPrimary: boolean
  isLocalChild: boolean
  gateway: FleetTeamGatewayAccount | null
  gatewayRelease: FleetTeamGatewayRelease | null
  authTerminal: FleetTeamAuthTerminal | null
  rsReauth: FleetTeamRsReauth | null
  canPromote: boolean
  canRemove: boolean
  canCancelInvite: boolean
  selectable: boolean
}

export function normalizeFleetTeamEmail(value: string | null | undefined) {
  return String(value || '').trim().toLowerCase()
}

export function fleetTeamDisplayName(team: FleetTeamTeam, mother?: FleetTeamMother | null) {
  return team.displayName || team.name || mother?.teamName || mother?.displayName
    || (team.teamId || mother?.accountId
      ? 'Team'
      : '')
}

export function fleetTeamWorkspaceId(team: FleetTeamTeam, mother?: FleetTeamMother | null) {
  const accountId = String(mother?.accountId || '').trim()
  if (accountId)
    return accountId
  const motherTeam = String(mother?.team || '').trim()
  if (motherTeam && motherTeam !== mother?.id)
    return motherTeam
  const teamId = String(team.teamId || '').trim()
  return teamId && teamId !== team.id
    ? teamId
    : ''
}

export function fleetTeamPrimaryOwnerEmail(team: FleetTeamTeam, mother?: FleetTeamMother | null) {
  return String(team.primaryOwnerEmail || mother?.primaryOwnerEmail || mother?.email || team.owner?.email || '').trim()
}

export function fleetTeamOwnerEmails(team: FleetTeamTeam, mother?: FleetTeamMother | null) {
  const emails = new Map<string, string>()
  const candidates = [
    fleetTeamPrimaryOwnerEmail(team, mother),
    ...(team.owners || []).map(owner => owner.email),
    team.owner?.email,
    ...(team.currentAccounts || [])
      .filter(account => account.accountType === 'team-owner' || isFleetTeamOwnerRole(account.role))
      .map(account => account.email),
  ]
  for (const email of candidates) {
    const key = normalizeFleetTeamEmail(email)
    if (key && email && !emails.has(key))
      emails.set(key, email.trim())
  }
  return [
    ...emails.values(),
  ]
}

function linkedGateway(gateway?: FleetTeamGatewayAccount | null) {
  return Boolean(gateway?.accountId && !['missing', 'deleted'].includes(gateway.role || ''))
}

type WindowKey = 'quota5h' | 'quota7d'

function remaining(value: unknown, updatedAt: string | null | undefined, resetAt: string | null | undefined, key: WindowKey, now: number) {
  const amount = finiteNumber(value)
  const updated = Date.parse(updatedAt || '')
  const reset = Date.parse(resetAt || '')
  const duration = key === 'quota5h'
    ? 18_000_000
    : 604_800_000
  if (amount === null || amount < 0 || amount > 100 || !(updated <= now && now < reset) || reset - updated > duration + 1000)
    return null
  return amount
}

function gatewayRemaining(gateway: FleetTeamGatewayAccount, key: WindowKey, now: number) {
  const window = gateway[key]
  return remaining(window?.remaining, gateway.quotaRefreshedAt, window?.resetAt, key, now)
}

function accountKind(
  gateway: FleetTeamGatewayAccount | null | undefined,
  record: FleetTeamMother | FleetTeamAccount | null | undefined,
  recordedBan: boolean,
  now: number,
): AccountKind | null {
  if (gateway?.stale || gateway?.role === 'unknown')
    return 'unverified'
  if (gateway?.errorReason === 'account_banned')
    return 'banned'
  if (recordedBan && !record?.recoveryVerified)
    return gateway?.healthy ? 'review' : 'banned'
  if (gateway?.workspaceMismatch) {
    if (gateway.role === 'image' && gateway.planType === 'free')
      return 'image'
    return gateway.role === 'pool' && gateway.planType === 'free'
      ? 'freePool'
      : 'otherWorkspace'
  }
  if (gateway?.groupMismatch)
    return 'mismatch'
  if (['review_required', 'ban_review'].includes(record?.authorizationResult?.status || ''))
    return 'review'
  if (!gateway)
    return null
  if (!linkedGateway(gateway))
    return 'unlinked'
  if (gateway.errorReason === 'account_unverified')
    return 'identity'
  if (gateway.errorReason === 'upstream_not_found')
    return 'upstream_missing'
  if (gateway.status === 'error' || gateway.errorReason)
    return 'credential_error'
  if (gateway.enabled === false || gateway.status === 'disabled')
    return 'disabled'
  if (gateway.status === 'quota_paused')
    return 'paused'
  if (gateway.status === 'rate_limited')
    return 'cooldown'
  const short = gatewayRemaining(gateway, 'quota5h', now)
  const week = gatewayRemaining(gateway, 'quota7d', now)
  const empty = short === 0 || week === 0
  if (empty !== (gateway.status === 'quota_exhausted'))
    return 'quota_review'
  if (empty)
    return 'exhausted'
  if (!gateway.healthy || gateway.status !== 'normal')
    return 'unverified'
  if ((gateway.quota5h && short === null) || (gateway.quota7d && week === null))
    return 'quota_review'
  return 'online'
}

export function fleetTeamStatusKind(
  team: FleetTeamTeam,
  mother?: FleetTeamMother | null,
  now = Date.now(),
): AccountKind {
  const status = String(mother?.status || team.status || '').toLowerCase()
  const accountStatus = String(mother?.accountStatus || '').toLowerCase()
  const banned = status === 'banned' || mother?.banStatus === 'banned'
    || mother?.recoveryBlocked === 'account_banned' || accountStatus === 'banned'
  const kind = accountKind(mother?.gateway, mother, banned, now)
  if (kind)
    return kind
  if (!fleetTeamWorkspaceId(team, mother))
    return 'unconfigured'
  if (status === 'login_required' || accountStatus === 'auth_required')
    return 'login_required'
  if (status === 'offline' || accountStatus === 'probe_blocked')
    return 'offline'
  if (status === 'online' || accountStatus === 'healthy')
    return 'online'
  return 'unconfigured'
}

export function spaceStatus(team: FleetTeamTeam, mother: FleetTeamMother | null | undefined, managementInvalid: boolean, now = Date.now()): FleetTeamStatusKind {
  const summary = team.memberSummary
  if (summary && summary.total > 0 && summary.banned === summary.total)
    return 'allBanned'
  const owner = fleetTeamStatusKind(team, mother, now)
  if (owner === 'unconfigured' || !fleetTeamWorkspaceId(team, mother))
    return 'unconfigured'
  if (managementInvalid || ['auth_required', 'forbidden', 'unavailable'].includes(mother?.managementStatus || ''))
    return 'unavailable'
  if (mother?.lastMembersProbe?.ok === false || mother?.lastSubscriptionProbe?.ok === false || ['degraded', 'blocked'].includes(mother?.managementStatus || ''))
    return 'syncFailed'
  if (!team.rosterVerified || summary?.groupMismatch || mother?.managementStatus !== 'ready')
    return 'attention'
  if (owner === 'banned' || mother.lastSubscriptionProbe?.seatSource === 'admin')
    return 'managed'
  return owner === 'online' && !summary?.banned
    ? 'normal'
    : 'attention'
}

export function fleetTeamDailyRotation(mother?: FleetTeamMother | null, team?: FleetTeamTeam | null) {
  const usage = team?.dailyRotationUsage || mother?.dailyRotationUsage
  const limit = Math.max(1, Number(usage?.limit ?? team?.dailyRotationLimit ?? mother?.dailyRotationLimit) || 3)
  const count = Math.max(0, Number(usage?.count) || 0)
  const remaining = Math.max(0, Number(usage?.remaining ?? limit - count) || 0)
  return { count, limit, remaining }
}

export function fleetTeamSeatNumbers(team: FleetTeamTeam) {
  const used = finiteNumber(team.seats?.used)
  const entitled = finiteNumber(team.seats?.entitled)
  const open = finiteNumber(team.seats?.open)
  return {
    used,
    entitled,
    open: open ?? (used !== null && entitled !== null
      ? Math.max(0, entitled - used)
      : null),
    reserved: Math.max(0, Number(team.seats?.reserved) || 0),
  }
}

export function resolveFleetTeamMembers(
  team: FleetTeamTeam,
  children: FleetTeamChild[],
  mother?: FleetTeamMother | null,
  now = Date.now(),
) {
  const rows = team.currentAccounts || []
  const memberCount = rows.filter(row => row.status !== 'invite_pending').length
  const childByEmail = new Map<string, FleetTeamChild | null>()
  for (const child of children) {
    const key = normalizeFleetTeamEmail(child.email)
    if (key) {
      childByEmail.set(key, childByEmail.has(key)
        ? null
        : child)
    }
  }
  const motherEmail = normalizeFleetTeamEmail(mother?.email) || normalizeFleetTeamEmail(fleetTeamPrimaryOwnerEmail(team, mother))
  const currentAccounts = rows.map((account, index): FleetTeamMemberView => {
    const email = String(account.email || '').trim()
    const emailKey = normalizeFleetTeamEmail(email)
    const localChild = childByEmail.get(emailKey) || null
    const membership = activeMembership(team, localChild)
    const isOwner = isFleetTeamOwnerRole(account.role) || account.accountType === 'team-owner'
    const status = String(account.status || 'unknown')
    const pendingInvite = status === 'invite_pending'
    const isMother = Boolean(emailKey) && emailKey === motherEmail
    const ambiguous = !emailKey || (!isMother && childByEmail.get(emailKey) === null)
    const gateway: FleetTeamGatewayAccount | null = ambiguous
      ? { role: 'unknown', stale: true }
      : (isMother && mother?.gateway) || account.gateway || localChild?.gateway || null
    const recordedBan = status === 'banned' || account.banStatus === 'banned'
      || localChild?.banStatus === 'banned' || localChild?.status === 'banned'
    const kind = isMother && mother
      ? fleetTeamStatusKind(team, mother, now)
      : accountKind(gateway, account.authorizationResult
          ? account
          : localChild || account, recordedBan, now)
    const banned = kind === 'banned'
    const showQuota = !pendingInvite && team.rosterVerified && mother?.lastMembersProbe?.ok !== false
      && !gateway?.stale && !gateway?.workspaceMismatch && gateway?.role !== 'unknown'
    const quota = (key: WindowKey) => {
      if (!showQuota)
        return null
      if (gateway && (linkedGateway(gateway) || gateway.quota5h || gateway.quota7d))
        return gatewayRemaining(gateway, key, now)
      if (!membership?.quotaVerified)
        return null
      return remaining(membership[key], membership.quotaUpdatedAt, membership[key === 'quota5h'
        ? 'quota5hResetAt'
        : 'quota7dResetAt'], key, now)
    }
    const quota5h = quota('quota5h')
    const quota7d = quota('quota7d')
    const quotaLocal = !linkedGateway(gateway) && (quota5h !== null || quota7d !== null)
    const fixedPrimary = String(team.rotationMode || 'fixed') !== 'rotating'
      && Boolean(emailKey)
      && emailKey === normalizeFleetTeamEmail(fleetTeamPrimaryOwnerEmail(team, mother))
    const canPromote = Boolean(localChild) && !isOwner && !banned && !recordedBan && !ambiguous && kind !== 'review' && !pendingInvite
    const canRemove = memberCount > 1 && !pendingInvite && !fixedPrimary && !['kicked', 'removed'].includes(status)
    const canCancelInvite = Boolean(localChild && account.inviteId) && pendingInvite
    return {
      key: localChild?.id || account.memberId || account.id || `${emailKey}:${index}`,
      account,
      localChild,
      childId: localChild?.id || null,
      memberId: account.memberId || null,
      email: email || localChild?.email || '',
      name: String(account.name || localChild?.name || ''),
      role: isOwner ? 'owner' : 'member',
      seatType: account.seatType || null,
      joinedAt: account.joinedAt || null,
      isMother,
      quotaLocal,
      quota5h,
      quota7d,
      accountKind: kind,
      status,
      banned,
      banReason: localChild?.banReason || account.banReason || (isMother ? mother?.banReason : null),
      bannedAt: localChild?.bannedAt || account.bannedAt || (isMother ? mother?.bannedAt : null),
      banConfirmedAt: localChild?.banConfirmedAt || account.banConfirmedAt || (isMother ? mother?.banConfirmedAt : null),
      banEvidence: localChild?.banEvidence || account.banEvidence || (isMother ? mother?.banEvidence : null),
      pendingInvite,
      fixedPrimary,
      isLocalChild: Boolean(localChild),
      gateway,
      gatewayRelease: localChild?.gatewayRelease || null,
      authTerminal: membership?.teamAuthTerminal || null,
      rsReauth: membership?.rsReauth || null,
      canPromote,
      canRemove,
      canCancelInvite,
      selectable: canPromote || canRemove,
    }
  })

  return currentAccounts
}

export function fleetTeamMemberTarget(row: FleetTeamMemberView): FleetTeamMemberTarget {
  return {
    ...(row.childId
      ? { childId: row.childId }
      : {}),
    ...(row.memberId
      ? { memberId: row.memberId }
      : {}),
    ...(row.email
      ? { email: row.email }
      : {}),
  }
}

export function isFleetTeamOwnerRole(role: string | null | undefined) {
  const normalized = String(role || '').trim().toLowerCase().replace(/[\s_]+/g, '-')
  return normalized === 'owner' || normalized === 'account-owner'
}

function activeMembership(team: FleetTeamTeam, child: FleetTeamChild | null): FleetTeamMembership | null {
  const workspaceId = normalizeFleetTeamEmail(team.teamId)
  if (!child?.joinedTeams || !workspaceId)
    return null
  return child.joinedTeams.find(entry => (
    normalizeFleetTeamEmail(entry.team) === workspaceId
    && entry.status === 'active'
  )) || null
}

function finiteNumber(value: unknown) {
  if (value === null || value === undefined || value === '')
    return null
  const numeric = Number(value)
  return Number.isFinite(numeric)
    ? numeric
    : null
}

function resultRecord(value: unknown) {
  return value !== null && typeof value === 'object' && !Array.isArray(value)
    ? value as Record<string, unknown>
    : null
}

/** 补位/只补位在母号和管理员都不可用时的跳过结果（单 Team 或批量全跳过） */
export function isSkippedManagementJob(job: Pick<FleetTeamJob, 'kind' | 'result'>) {
  const single = job.kind === 'refill' || job.kind === 'fill'
  const batch = job.kind === 'refill-all' || job.kind === 'fill-all' || job.kind === 'maintenance'
  if (!single && !batch)
    return false
  const record = resultRecord(job.result)
  if (!record)
    return false
  if (record.code === 'management_unavailable')
    return true
  return single && record.skipped === true
}

export function refillBatchCounts(job: FleetTeamJob) {
  if (job.kind !== 'refill-all' && job.kind !== 'fill-all')
    return null
  const result = job.result
  if (!result || !Array.isArray(result.teams) || !Array.isArray(result.kicked))
    return null
  if (!Array.isArray(result.joined))
    return null
  const counts = {
    success: 0,
    partial: 0,
    failed: 0,
    skipped: Array.isArray(result.skipped)
      ? result.skipped.length
      : 0,
    removed: result.kicked.length,
    joined: result.joined.length,
  }
  for (const team of result.teams) {
    if (team?.status === 207 || team?.status === 'partial')
      counts.partial++
    else if (team?.ok === true)
      counts.success++
    else
      counts.failed++
  }
  return counts
}

// 批量回执缺少 Team ID。仅在起止时间能唯一匹配本轮时显示该项原因。
export function refillFailureMessages(jobs: FleetTeamJob[], removalUnconfirmed: string) {
  const messages = new Map<string, string>()
  for (const job of jobs) {
    const results = Array.isArray(job.result?.teams)
      ? job.result.teams
      : [job.result]
    for (const item of results) {
      const result = resultRecord(item)
      const progress = resultRecord(result?.rotationProgress)
      if (!result || !progress?.startedAt || !progress.endedAt || progress.status !== 'partial')
        continue
      const key = [progress.startedAt, progress.endedAt].join('/')
      const reasons = new Set<string>()
      for (const failures of [result.kickFailures, result.joinFailures]) {
        if (!Array.isArray(failures))
          continue
        for (const entry of failures) {
          const failure = resultRecord(entry)
          const message = failure?.code === 'roster_unconfirmed' && failures === result.kickFailures
            ? removalUnconfirmed
            : failure?.message || failure?.code
          if (typeof message === 'string' && message.trim())
            reasons.add(message.trim())
        }
      }
      messages.set(key, messages.has(key)
        ? ''
        : [...reasons].join(' · '))
    }
  }
  return messages
}

export function managementSkipTimes(jobs: FleetTeamJob[]) {
  const times = new Map<string, number>()
  for (const job of jobs) {
    if (!job.result || !job.finishedAt)
      continue
    const batch = ['refill-all', 'fill-all', 'maintenance'].includes(job.kind)
    const skipped = batch && Array.isArray(job.result.skipped)
      ? job.result.skipped
      : isSkippedManagementJob(job)
        ? [job.result]
        : []
    const time = Date.parse(job.finishedAt)
    for (const item of skipped) {
      const id = resultRecord(item)?.motherId
      if (typeof id === 'string' && time > (times.get(id) ?? 0))
        times.set(id, time)
    }
  }
  return times
}

export function managementIssue(mother: FleetTeamMother | null, team: FleetTeamTeam, skips: Map<string, number>) {
  const progress = team.rotationProgress || mother?.rotationProgress
  if (progress?.status === 'running')
    return null
  const skippedAt = skips.get(team.id)
  if (skippedAt) {
    const syncedAt = Date.parse(mother?.lastSuccessfulMembersSyncAt || '') || 0
    const updatedAt = Date.parse(progress?.updatedAt || progress?.endedAt || progress?.startedAt || '') || 0
    if (skippedAt > Math.max(syncedAt, updatedAt))
      return 'skipped'
  }
  if (['auth_required', 'forbidden', 'unavailable'].includes(mother?.managementStatus || ''))
    return 'invalid'
  return null
}

/** 批量补位/自动维护全部跳过时的 Team 数；单 Team 跳过返回 null */
export function skippedManagementJobCount(job: Pick<FleetTeamJob, 'kind' | 'result'>) {
  if (!isSkippedManagementJob(job))
    return null
  if (job.kind === 'refill' || job.kind === 'fill')
    return null
  const record = resultRecord(job.result)
  if (!record)
    return 0
  if (Array.isArray(record.skipped) && record.skipped.length > 0)
    return record.skipped.length
  const message = typeof record.message === 'string'
    ? record.message
    : ''
  const match = message.match(/(\d+)\s*个\s*Team\s*都需要转移/)
  if (match)
    return Number(match[1] ?? 0)
  return Array.isArray(record.skipped)
    ? record.skipped.length
    : 0
}
