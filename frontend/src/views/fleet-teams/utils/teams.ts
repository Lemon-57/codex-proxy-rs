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
  return String(team.primaryOwnerEmail || team.owner?.email || mother?.primaryOwnerEmail || mother?.email || '').trim()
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
) {
  const rows = team.currentAccounts || []
  const ownerEmails = new Set([
    team.primaryOwnerEmail,
    team.owner?.email,
    ...(team.owners || []).map(owner => owner.email),
  ].map(normalizeFleetTeamEmail).filter(Boolean))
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
    const isOwner = isFleetTeamOwnerRole(account.role)
      || account.accountType === 'team-owner'
      || ownerEmails.has(emailKey)
    const status = String(account.status || localChild?.status || 'active')
    const banned = status === 'banned'
      || account.banStatus === 'banned'
      || localChild?.banStatus === 'banned'
    const pendingInvite = hasPendingInvite(localChild)
    const fixedPrimary = String(team.rotationMode || 'fixed') !== 'rotating'
      && Boolean(emailKey)
      && emailKey === normalizeFleetTeamEmail(team.primaryOwnerEmail || team.owner?.email)
    const canPromote = Boolean(localChild) && !isOwner && !banned && !pendingInvite
    const canRemove = rows.length > 1 && !fixedPrimary && !['kicked', 'removed'].includes(status)
    const canCancelInvite = Boolean(localChild) && pendingInvite
    return {
      key: localChild?.id || account.memberId || account.id || `${emailKey}:${index}`,
      account,
      localChild,
      childId: localChild?.id || null,
      memberId: account.memberId || null,
      email: email || localChild?.email || '',
      name: String(account.name || localChild?.name || ''),
      role: isOwner ? 'owner' : 'member',
      seatType: account.seatType || membership?.seatType || localChild?.seatType || null,
      joinedAt: account.joinedAt || membership?.joinedAt || localChild?.joinedAt || null,
      quota5h: finiteNumber(account.quota5h ?? membership?.quota5h ?? localChild?.quota5h),
      quota7d: finiteNumber(account.quota7d ?? membership?.quota7d ?? localChild?.quota7d),
      status,
      banned,
      pendingInvite,
      fixedPrimary,
      isLocalChild: Boolean(localChild),
      gateway: localChild?.gateway || account.gateway || null,
      gatewayRelease: localChild?.gatewayRelease || null,
      authTerminal: membership?.teamAuthTerminal || null,
      rsReauth: membership?.rsReauth || null,
      canPromote,
      canRemove,
      canCancelInvite,
      selectable: canPromote || canRemove,
    }
  })

  const seenChildren = new Set(currentAccounts.map(row => row.childId).filter(Boolean))
  const seenEmails = new Set(currentAccounts.map(row => normalizeFleetTeamEmail(row.email)).filter(Boolean))
  const workspaceKey = normalizeFleetTeamEmail(team.teamId)
  const pendingRows = children
    .filter((child) => {
      const pending = hasPendingInvite(child)
      if (!pending || seenChildren.has(child.id) || seenEmails.has(normalizeFleetTeamEmail(child.email)))
        return false
      return workspaceKey !== '' && (
        normalizeFleetTeamEmail(child.pendingWorkspaceId) === workspaceKey
        || normalizeFleetTeamEmail(child.team) === workspaceKey
        || (child.joinedTeams || []).some(entry => normalizeFleetTeamEmail(entry.team) === workspaceKey)
      )
    })
    .map((child): FleetTeamMemberView => {
      const email = String(child.email || '').trim()
      const status = String(child.status || 'invite_pending')
      const account: FleetTeamAccount = {
        id: child.id,
        email,
        name: child.name,
        role: 'member',
        status,
        seatType: child.seatType,
        joinedAt: child.joinedAt,
        quota5h: child.quota5h,
        quota7d: child.quota7d,
        credentialsStatus: child.credentialsStatus,
        gateway: child.gateway,
        memberId: child.memberId,
        accountType: 'team-member',
      }
      return {
        key: child.id,
        account,
        localChild: child,
        childId: child.id,
        memberId: child.memberId || null,
        email,
        name: String(child.name || ''),
        role: 'member',
        seatType: child.seatType || null,
        joinedAt: child.joinedAt || null,
        quota5h: finiteNumber(child.quota5h),
        quota7d: finiteNumber(child.quota7d),
        status,
        banned: status === 'banned' || child.banStatus === 'banned',
        pendingInvite: true,
        fixedPrimary: false,
        isLocalChild: true,
        gateway: child.gateway || null,
        gatewayRelease: child.gatewayRelease || null,
        authTerminal: null,
        rsReauth: null,
        canPromote: false,
        canRemove: false,
        canCancelInvite: true,
        selectable: false,
      }
    })

  return [
    ...currentAccounts,
    ...pendingRows,
  ]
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
  )) || child.joinedTeams.find(entry => (
    normalizeFleetTeamEmail(entry.team) === workspaceId
  )) || null
}

function finiteNumber(value: unknown) {
  const numeric = Number(value)
  return Number.isFinite(numeric)
    ? numeric
    : null
}

function hasPendingInvite(child: FleetTeamChild | null | undefined) {
  return Boolean(child?.pendingInviteId) || child?.joinStatus === 'invite_pending'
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
