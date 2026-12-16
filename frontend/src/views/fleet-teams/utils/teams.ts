import type {
  FleetTeamAccount,
  FleetTeamAuthTerminal,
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

export type FleetTeamStatusKind
  = | 'online'
    | 'offline'
    | 'unconfigured'
    | 'login_required'
    | 'banned'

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
  quota5h: number | null
  quota7d: number | null
  status: string
  banned: boolean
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

export function fleetTeamStatusKind(
  team: FleetTeamTeam,
  mother?: FleetTeamMother | null,
): FleetTeamStatusKind {
  const status = String(mother?.status || team.status || '').toLowerCase()
  const accountStatus = String(mother?.accountStatus || '').toLowerCase()
  const banned = status === 'banned'
    || mother?.banStatus === 'banned'
    || accountStatus === 'banned'

  if (banned)
    return 'banned'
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
) {
  const rows = team.currentAccounts || []
  const memberCount = rows.filter(row => row.status !== 'invite_pending').length
  const childById = new Map(children.map(child => [child.id, child]))
  const childByEmail = new Map(
    children
      .filter(child => child.email)
      .map(child => [
        normalizeFleetTeamEmail(child.email),
        child,
      ]),
  )

  const currentAccounts = rows.map((account, index): FleetTeamMemberView => {
    const email = String(account.email || '').trim()
    const emailKey = normalizeFleetTeamEmail(email)
    const localChild = childById.get(account.id) || childByEmail.get(emailKey) || null
    const membership = activeMembership(team, localChild)
    const isOwner = isFleetTeamOwnerRole(account.role) || account.accountType === 'team-owner'
    const status = String(account.status || 'unknown')
    const pendingInvite = status === 'invite_pending'
    const gateway = account.gateway || localChild?.gateway || null
    const banned = gateway?.errorReason === 'account_banned' && !gateway.stale
    const showQuota = !pendingInvite && team.rosterVerified && mother?.lastMembersProbe?.ok !== false
      && !gateway?.stale && membership?.quotaVerified && membership.quotaUpdatedAt
    const fixedPrimary = String(team.rotationMode || 'fixed') !== 'rotating'
      && Boolean(emailKey)
      && emailKey === normalizeFleetTeamEmail(team.primaryOwnerEmail || team.owner?.email)
    const canPromote = Boolean(localChild) && !isOwner && !banned && !pendingInvite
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
      quota5h: !showQuota
        ? null
        : finiteNumber(membership.quota5h),
      quota7d: !showQuota
        ? null
        : finiteNumber(membership.quota7d),
      status,
      banned,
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
  const joined = typeof result.acceptedSeats === 'number'
    ? result.acceptedSeats
    : Array.isArray(result.joined)
      ? result.joined.length
      : null
  if (typeof joined !== 'number')
    return null
  const counts = {
    success: 0,
    partial: 0,
    failed: 0,
    skipped: Array.isArray(result.skipped)
      ? result.skipped.length
      : 0,
    removed: result.kicked.length,
    joined,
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
  if (mother?.managementStatus === 'auth_required' || mother?.managementStatus === 'forbidden')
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
