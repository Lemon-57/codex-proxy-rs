import type { RequestOptions } from '../request'
import request from '../request'

const FLEET_TEAM_BASE_URL = '/api/admin/fleet/team'

export type FleetTeamRotationMode = 'fixed' | 'rotating'
export type FleetTeamInviteSeatType = 'auto' | 'default' | 'prolite' | 'usage_based'
export type FleetTeamJobStatus = 'queued' | 'running' | 'done' | 'failed'
export type FleetTeamSeatSource = 'mother' | 'admin' | 'cached'
export type FleetTeamGatewayRole
  = | 'pool'
    | 'image'
    | 'member'
    | 'mother'
    | 'other'
    | 'missing'
    | 'deleted'
    | 'released'
    | 'left_pool'
    | 'unknown'

export interface FleetTeamGatewayGroup {
  id?: string | null
  name?: string | null
}

/** 网关账号摘要：只含账号 ID、角色、分组与状态，不含凭据 */
export interface FleetTeamGatewayAccount {
  quota5h?: { remaining: number, resetAt: string } | null
  quota7d?: { remaining: number, resetAt: string } | null
  quotaRefreshedAt?: string | null
  healthy?: boolean
  groupMismatch?: boolean
  workspaceMismatch?: boolean
  workspaceName?: string | null
  accountId?: string | null
  role?: FleetTeamGatewayRole | null
  groups?: FleetTeamGatewayGroup[]
  workspaceId?: string | null
  planType?: string | null
  enabled?: boolean | null
  status?: string | null
  errorReason?: string | null
  checkedAt?: string | null
  deletedAt?: string | null
  stale?: boolean | null
  checkError?: string | null
}

/** 成员已移出 Team、但网关账号尚未处理成功时的待重试记录 */
export interface FleetTeamGatewayRelease {
  accountId?: string | null
  motherId?: string | null
  team?: string | null
  workspaceId?: string | null
  banned?: boolean | null
  since?: string | null
  attempts?: number | null
  lastError?: {
    code?: string | null
    message?: string | null
  } | null
  updatedAt?: string | null
}

export interface FleetTeamCredentialsStatus {
  hasPassword?: boolean
  hasTotp?: boolean
  hasAccessToken?: boolean
  hasRefreshToken?: boolean
  canAcquire?: boolean
}

export interface FleetTeamOwner {
  email?: string | null
  name?: string | null
  userId?: string | null
}

export interface FleetTeamMembership {
  team?: string | null
  status?: string | null
  joinedAt?: string | null
  removedAt?: string | null
  cooldownAt?: string | null
  retryAfter?: string | null
  rejoinEligible?: boolean | null
  reason?: string | null
  seatType?: string | null
  quota5h?: number | null
  quota7d?: number | null
  quotaUpdatedAt?: string | null
  quotaVerified?: boolean
  quota5hResetAt?: string | null
  quota7dResetAt?: string | null
  teamAuthTerminal?: FleetTeamAuthTerminal | null
  rsReauth?: FleetTeamRsReauth | null
}

/** Team OAuth 自动重登已停止、等待人工处理的原因 */
export interface FleetTeamAuthTerminal {
  code?: string | null
  message?: string | null
  at?: string | null
}

/** Team 检测为该成员提交的 RS 重新授权：submitted 跟踪中，success/failed/review/unknown/cancelled 已结束，skipped 未提交 */
export interface FleetTeamRsReauth {
  status?: string | null
  code?: string | null
  message?: string | null
  rsAccountId?: string | null
  submittedAt?: string | null
  finishedAt?: string | null
  at?: string | null
  recheck?: {
    ok?: boolean | null
    message?: string | null
    at?: string | null
  } | null
}

export interface FleetTeamLoginState {
  status?: string | null
  message?: string | null
  browserRequired?: boolean
  authUrl?: string | null
  lastAttemptAt?: string | null
}

interface AuthorizationResult {
  status: 'account_banned' | 'ban_review' | 'failed' | 'review_required' | 'success'
  finishedAt: number
}

export interface FleetTeamBanEvidence {
  teamId?: string | null
  source?: string | null
  status?: number | null
  code?: string | null
  message?: string | null
  detectedAt?: string | null
  jobRequestId?: string | null
}

export interface FleetTeamAccount {
  recoveryVerified?: boolean
  authorizationResult?: AuthorizationResult | null
  inviteId?: string | null
  id: string
  email?: string | null
  name?: string | null
  role?: string | null
  seatType?: string | null
  joinedAt?: string | null
  quota5h?: number | null
  quota7d?: number | null
  status?: string | null
  accountType?: string | null
  memberId?: string | null
  accountUserId?: string | null
  credentialsStatus?: FleetTeamCredentialsStatus | null
  gateway?: FleetTeamGatewayAccount | null
  joinedTeams?: FleetTeamMembership[]
  banStatus?: string | null
  bannedAt?: string | null
  banConfirmedAt?: string | null
  banReason?: string | null
  banEvidence?: FleetTeamBanEvidence | null
  tokenScope?: string | null
  pendingInviteId?: string | null
  pendingWorkspaceId?: string | null
  joinStatus?: string | null
  ownerRoleStatus?: string | null
  login?: FleetTeamLoginState | null
}

export interface FleetTeamChild extends FleetTeamAccount {
  deviceId?: string | null
  plan?: string | null
  team?: string | null
  token?: string | null
  hasAccessToken?: boolean
  quotaSnapshot?: Record<string, unknown> | null
  workspaceHistory?: FleetTeamMembership[]
  loginStatus?: string | null
  loginMessage?: string | null
  gatewayRelease?: FleetTeamGatewayRelease | null
}

export interface FleetTeamProbe {
  ok?: boolean
  status?: number | null
  message?: string | null
  latencyMs?: number | null
  attemptedAt?: string | null
  total?: number | null
  seatSource?: FleetTeamSeatSource | null
  seatSnapshotAt?: string | null
}

export interface FleetTeamRotationStep {
  id: string
  label?: string
  status?: string
  startedAt?: string | null
  endedAt?: string | null
  durationMs?: number | null
}

export interface FleetTeamRotationProgress {
  status?: string | null
  current?: string | null
  message?: string | null
  account?: string | null
  startedAt?: string | null
  updatedAt?: string | null
  endedAt?: string | null
  durationMs?: number | null
  steps?: FleetTeamRotationStep[]
  summary?: Record<string, unknown> | null
}

export interface FleetTeamDailyRotationUsage {
  date?: string | null
  count?: number | null
  limit?: number | null
  remaining?: number | null
}

export interface FleetTeamSeats {
  used?: number | null
  entitled?: number | null
  open?: number | null
  reserved?: number | null
}

export interface FleetTeamTeam {
  id: string
  teamId?: string | null
  name?: string | null
  displayName?: string | null
  rotationMode?: FleetTeamRotationMode | string | null
  rotationEnabled?: boolean
  inviteSeatType?: FleetTeamInviteSeatType | string | null
  dailyRotationLimit?: number | null
  dailyRotationUsage?: FleetTeamDailyRotationUsage | null
  owner?: FleetTeamOwner | null
  primaryOwnerEmail?: string | null
  owners?: FleetTeamOwner[]
  seats?: FleetTeamSeats | null
  status?: string | null
  gateway?: FleetTeamGatewayAccount | null
  lastCheck?: string | null
  lastSync?: string | null
  rosterVerified?: boolean
  rotationProgress?: FleetTeamRotationProgress | null
  memberSummary?: { total: number, banned: number, groupMismatch: number }
  memberEmails?: string[]
  currentAccounts?: FleetTeamAccount[]
}

export interface FleetTeamMother {
  recoveryVerified?: boolean
  authorizationResult?: AuthorizationResult | null
  bannedAt?: string | null
  banConfirmedAt?: string | null
  banEvidence?: FleetTeamBanEvidence | null
  recoveryBlocked?: string | null
  id: string
  email?: string | null
  name?: string | null
  teamName?: string | null
  displayName?: string | null
  accountId?: string | null
  team?: string | null
  chatgptUserId?: string | null
  planType?: string | null
  status?: string | null
  accountStatus?: string | null
  managementStatus?: string | null
  banStatus?: string | null
  banReason?: string | null
  rotationMode?: FleetTeamRotationMode | string | null
  rotationEnabled?: boolean
  inviteSeatType?: FleetTeamInviteSeatType | string | null
  dailyRotationLimit?: number | null
  dailyRotationUsage?: FleetTeamDailyRotationUsage | null
  primaryOwnerEmail?: string | null
  credentialsStatus?: FleetTeamCredentialsStatus | null
  gateway?: FleetTeamGatewayAccount | null
  lastCheck?: string | null
  lastWorkspaceSyncAt?: string | null
  lastSuccessfulMembersSyncAt?: string | null
  lastTeamSetup?: { ok?: boolean, code?: string | null, message?: string | null, attemptedAt?: string | null } | null
  lastProbe?: FleetTeamProbe | null
  lastMembersProbe?: FleetTeamProbe | null
  lastSubscriptionProbe?: FleetTeamProbe | null
  rotationProgress?: FleetTeamRotationProgress | null
  lastTransfer?: {
    from?: string | null
    to?: string | null
    team?: string | null
    accountId?: string | null
    poolAccount?: FleetTeamTransferPoolResult | null
  } | null
  seats?: number | null
  used?: number | null
  seatClaimsCount?: number | null
  ownerAccounts?: FleetTeamOwnerAccount[]
}

export interface FleetTeamOwnerAccount extends FleetTeamOwner {
  token?: string | null
  hasAccessToken?: boolean
  tokenScope?: string | null
  credentialsStatus?: FleetTeamCredentialsStatus | null
}

export interface FleetTeamGatewaySchedule {
  concurrencyLimit?: number | null
  weight?: number | null
}

export interface FleetTeamGatewaySettings {
  poolGroupId?: string | null
  memberGroupId?: string | null
  motherGroupId?: string | null
  member?: FleetTeamGatewaySchedule | null
  mother?: FleetTeamGatewaySchedule | null
}

export interface FleetTeamSettings {
  autoRefill?: boolean
  threshold?: number
  checkInterval?: number
  kickOnExhausted?: boolean
  kickWindow?: string
  kickAfterHours?: number
  promoteJoinedAccounts?: boolean
  concurrency?: number
  gateway?: FleetTeamGatewaySettings | null
}

export interface FleetTeamStateGateway {
  pool: number
  ready: number
  legacy: number
}

export interface FleetTeamState {
  settings?: FleetTeamSettings | null
  gateway?: FleetTeamStateGateway | null
  teams: FleetTeamTeam[]
  mothers: FleetTeamMother[]
  children: FleetTeamChild[]
  updatedAt?: string | null
}

export interface FleetTeamJobProgress {
  done: number
  total: number
  message: string
}

export interface FleetTeamJobResult {
  ok?: boolean
  code?: string | null
  message?: string | null
  warning?: string | null
  [key: string]: unknown
}

export interface FleetTeamJob<TResult = FleetTeamJobResult> {
  id: string
  kind: string
  label: string
  status: FleetTeamJobStatus
  createdAt: string | null
  startedAt: string | null
  finishedAt: string | null
  progress: FleetTeamJobProgress
  partial: boolean
  cancellable?: boolean
  cancelRequested?: boolean
  result: TResult | null
  error: string | null
}

export interface FleetTeamJobResponse<TResult = FleetTeamJobResult> {
  job: FleetTeamJob<TResult>
}

export interface FleetTeamJobsResponse {
  jobs: FleetTeamJob[]
}

export interface FleetTeamDiscoverResult extends FleetTeamJobResult {
  status?: number
  needsInput?: boolean
  phoneVerificationRequired?: boolean
  browserRequired?: boolean
  actionUrl?: string | null
  authUrl?: string | null
  setupId?: string | null
  workspaces?: FleetTeamWorkspaceChoice[]
  mother?: FleetTeamMother | null
  state?: FleetTeamState | null
}

export interface FleetTeamWorkspaceChoice {
  id: string
}

export interface FleetTeamRecoverResult extends FleetTeamJobResult {
  status?: number
  mother?: FleetTeamMother | null
}

export interface FleetTeamSyncResult extends FleetTeamJobResult {
  status?: number
  motherId?: string
  accountId?: string
  subscription?: unknown
  seatSnapshot?: unknown
  members?: unknown[]
  subscriptionResult?: unknown
  membersResult?: unknown
  seatSource?: FleetTeamSeatSource | null
  seatSnapshotAt?: string | null
  state?: FleetTeamState
}

export interface FleetTeamCheckResult extends FleetTeamJobResult {
  status?: number
  motherId?: string
  ownerProbe?: unknown
  checked?: number
  results?: unknown[]
  seatSnapshot?: unknown
  members?: unknown[]
  seatSource?: FleetTeamSeatSource | null
  syncOk?: boolean
  probesOk?: boolean
  renewedTeamTokens?: number
  renewedFreeTokens?: number
  bannedAccounts?: unknown[]
  managerRecovery?: unknown
}

export interface FleetTeamCheckAllResult extends FleetTeamJobResult {
  status?: number
  checked?: number
  teamCount?: number
  succeeded?: number
  failed?: number
  teams?: FleetTeamCheckResult[]
}

export interface FleetTeamRefillAdminResult {
  ok?: boolean
  action?: string | null
  id?: string | null
  email?: string | null
  code?: string | null
  message?: string | null
  status?: number
}

export interface FleetTeamRefillManagement {
  motherUsable?: boolean
  usableAdmins?: number
}

export interface FleetTeamGatewayRetryResult {
  ok?: boolean
  status?: number | null
  attempted?: number | null
  released?: number | null
  remaining?: number | null
  failed?: FleetTeamRefillFailure[] | null
}

export interface FleetTeamGatewayAdoptResult {
  id?: string | null
  email?: string | null
  ok?: boolean
  status?: number | null
  action?: string | null
  code?: string | null
  message?: string | null
}

export interface FleetTeamGatewayReloginResult {
  id?: string | null
  email?: string | null
  ok?: boolean
  status?: number | null
  code?: string | null
  message?: string | null
  gateway?: {
    ok?: boolean
    status?: number | null
    action?: string | null
    code?: string | null
    message?: string | null
  } | null
}

export interface FleetTeamReleaseResult {
  ok?: boolean
  status?: number | null
  action?: 'returned' | 'disabled' | 'deleted' | 'absent' | string | null
  via?: 'refresh' | 'login' | 'retry' | string | null
  banUnconfirmed?: boolean
  deleted?: number | null
  kept?: number | null
  bannedBy?: string | null
  code?: string | null
  message?: string | null
}

export interface FleetTeamReleasedMember {
  id?: string | null
  email?: string | null
  banned?: boolean | null
  admin?: boolean | null
  result?: FleetTeamReleaseResult | null
}

export interface FleetTeamRefillGatewayResult {
  check?: FleetTeamJobResult | null
  mother?: FleetTeamJobResult | null
  pool?: FleetTeamJobResult | null
  retried?: FleetTeamGatewayRetryResult | null
  released?: FleetTeamReleasedMember[] | null
  adopted?: FleetTeamGatewayAdoptResult[] | null
  relogin?: FleetTeamGatewayReloginResult[] | null
  deleted?: number
}

export interface FleetTeamRefillFailure {
  id?: string | null
  email?: string | null
  ok?: boolean
  status?: number | null
  phase?: string | null
  code?: string | null
  message?: string | null
  [key: string]: unknown
}

export interface FleetTeamSkippedTeam {
  motherId?: string | null
  team?: string | null
  reason?: string | null
}

export interface FleetTeamRefillResult extends FleetTeamJobResult {
  status?: number
  kicked?: unknown[]
  joined?: unknown[]
  acceptedSeats?: number
  unfilledSeats?: number
  pendingSync?: unknown[]
  kickFailures?: FleetTeamRefillFailure[]
  joinFailures?: FleetTeamRefillFailure[]
  rotationLimitSkipped?: unknown[]
  kickWindow?: string | null
  kickAfterHours?: number | null
  dailyRotationUsage?: FleetTeamDailyRotationUsage | null
  rotationProgress?: FleetTeamRotationProgress | null
  seatsInUse?: number | null
  seatsOpen?: number | null
  seatSnapshot?: unknown
  seatSource?: FleetTeamSeatSource | null
  seatSnapshotAt?: string | null
  rotateExhausted?: boolean
  skipped?: boolean
  management?: FleetTeamRefillManagement | null
  adminRemoved?: boolean
  admin?: FleetTeamRefillAdminResult | null
  gateway?: FleetTeamRefillGatewayResult | null
}

export interface FleetTeamRefillAllResult extends FleetTeamJobResult {
  status?: number
  teamCount?: number
  kicked?: unknown[]
  joined?: unknown[]
  acceptedSeats?: number
  deleted?: number
  adminsReplaced?: number
  skipped?: FleetTeamSkippedTeam[] | null
  pool?: unknown
  teams?: FleetTeamRefillResult[]
}

export interface FleetTeamPromoteResult extends FleetTeamJobResult {
  status?: number
  promoted?: unknown[]
  failed?: unknown[]
  skipped?: unknown[]
  state?: FleetTeamState
}

export interface FleetTeamNormalizeResult extends FleetTeamJobResult {
  status?: number
  kept?: unknown
  demoted?: unknown[]
  failed?: unknown[]
  state?: FleetTeamState
}

export interface FleetTeamKickResult extends FleetTeamJobResult {
  status?: number
  childId?: string | null
  email?: string | null
  memberId?: string | null
  alreadyRemoved?: boolean
  gateway?: FleetTeamReleaseResult | null
  gatewayError?: string | null
}

export interface FleetTeamCancelInviteResult extends FleetTeamJobResult {
  status?: number
  state?: FleetTeamState
}

export interface FleetTeamRemovedMember {
  id?: string | null
  childId?: string | null
  memberId?: string | null
  email?: string | null
  alreadyRemoved?: boolean
  gateway?: FleetTeamReleaseResult | null
  gatewayError?: string | null
}

export interface FleetTeamBatchRemoveResult extends FleetTeamJobResult {
  gatewayFailed?: number
  removed?: FleetTeamRemovedMember[] | null
  failed?: unknown[]
  state?: FleetTeamState
}

export interface FleetTeamBatchKickResult extends FleetTeamJobResult {
  status?: number
  gatewayFailed?: number
  kicked?: FleetTeamRemovedMember[] | null
  failed?: unknown[]
  state?: FleetTeamState
}

export interface FleetTeamClearTeamResult {
  motherId?: string | null
  ok?: boolean
  status?: number | null
  team?: string | null
  message?: string | null
  removed?: FleetTeamRemovedMember[] | null
  failed?: unknown[]
}

export interface FleetTeamClearMembersResult extends FleetTeamJobResult {
  total?: number
  processed?: number
  removed?: number
  failed?: number
  gatewayFailed?: number
  blockedTeams?: number
  teams?: FleetTeamClearTeamResult[]
}

export interface FleetTeamTransferPoolResult {
  ok?: boolean
  code?: string | null
  message?: string | null
  state?: string | null
  rsAccountId?: string | null
  groupId?: string | null
  groupName?: string | null
}

export interface FleetTeamTransferResult extends FleetTeamJobResult {
  status?: number
  from?: string | null
  to?: string
  team?: string
  accountId?: string
  poolAccount?: FleetTeamTransferPoolResult | null
}

export interface FleetTeamGatewaySyncPool {
  ok?: boolean
  status?: number
  code?: string | null
  message?: string | null
  poolGroup?: string | null
  accounts?: number
  ready?: number
  adopted?: number
  updated?: number
  left?: number
  withoutLogin?: number
}

export interface FleetTeamGatewaySyncTeam {
  motherId?: string
  team?: string
  ok?: boolean
  code?: string | null
  message?: string | null
  members?: unknown
  pendingRelease?: FleetTeamGatewayRetryResult | null
}

export interface FleetTeamGatewaySyncResult extends FleetTeamJobResult {
  pool?: FleetTeamGatewaySyncPool | null
  poolError?: FleetTeamJobResult | null
  teams?: FleetTeamGatewaySyncTeam[]
  processed?: number
  mothersPlaced?: number
  mothersBanned?: number
  mothersFailed?: number
  pendingReleaseFailed?: number
  cancelled?: boolean
}

export interface FleetTeamDiscoverPayload {
  email: string
  name?: string
  password: string
  totp: string
  teamName?: string
  workspaceId?: string
  accountId?: string
  setupId?: string
  verificationCode?: string
  rotationMode?: FleetTeamRotationMode
  rotationEnabled?: boolean
  dailyRotationLimit?: number
  inviteSeatType?: FleetTeamInviteSeatType
  primaryOwnerEmail?: string
  childId?: string
  motherId?: string
}

export interface FleetTeamMotherCreatePayload {
  id?: string
  email: string
  name?: string
  teamName?: string
  displayName?: string
  accountId: string
  team: string
  password?: string
  totp?: string
  accessToken?: string
  refreshToken?: string
  chatgptUserId?: string
  planType?: string
  primaryOwnerEmail?: string
  seats?: number | null
  used?: number | null
  rotationMode: FleetTeamRotationMode
  rotationEnabled: boolean
  inviteSeatType: FleetTeamInviteSeatType
  dailyRotationLimit: number
}

export interface FleetTeamMotherUpdatePayload {
  email?: string
  name?: string
  teamName?: string
  displayName?: string
  password?: string
  totp?: string
  accessToken?: string
  refreshToken?: string
  chatgptUserId?: string
  planType?: string
  primaryOwnerEmail?: string
  seats?: number | null
  accountId?: string
  team?: string
  rotationMode?: FleetTeamRotationMode
  rotationEnabled?: boolean
  inviteSeatType?: FleetTeamInviteSeatType
  dailyRotationLimit?: number
}

export interface FleetTeamMotherRecoverPayload {
  email: string
  password?: string
  totp?: string
}

export interface FleetTeamCancelInvitePayload {
  motherId?: string
  workspaceId?: string
  inviteId?: string
  deviceId?: string
}

export interface FleetTeamDeleteMotherResult {
  ok?: boolean
  deleted?: {
    id?: string
    teamId?: string | null
    detached?: number
  }
  state: FleetTeamState
}

export interface FleetTeamMemberTarget {
  childId?: string
  memberId?: string
  email?: string
}

export interface FleetTeamTransferTeam {
  id: string
  name: string
  email: string
  accountId: string
  seats?: number | null
  used?: number | null
  identified: boolean
  manageable: boolean
}

export interface FleetTeamTransferAccount {
  id: string
  email: string
  name: string
  plan?: string | null
  status?: string | null
  loginStatus?: string | null
  hasAccessToken: boolean
  hasRefreshToken: boolean
  hasPassword: boolean
  hasTotp: boolean
}

export interface FleetTeamTransferCandidates {
  ok: boolean
  teams: FleetTeamTransferTeam[]
  accounts: FleetTeamTransferAccount[]
}

export interface FleetTeamTransferPayload {
  motherId: string
  childId: string
  confirm: true
}

function teamUrl(path: string) {
  return `${FLEET_TEAM_BASE_URL}/${path}`
}

function encodedId(value: string) {
  return encodeURIComponent(value)
}

export function fleetTeamGetState(
  params: { includeHistory?: boolean, polling?: boolean, view?: 'overview', detailTeamId?: string } = {},
  options: RequestOptions = {},
) {
  return request<FleetTeamState>({
    url: teamUrl('state'),
    method: 'GET',
    params,
    ...options,
  })
}

export function fleetTeamGetJobs(options: RequestOptions = {}) {
  return request<FleetTeamJobsResponse>({
    url: teamUrl('jobs'),
    method: 'GET',
    ...options,
  })
}

export function fleetTeamGetJob(
  id: string,
  options: RequestOptions = {},
) {
  return request<FleetTeamJob>({
    url: teamUrl(`jobs/${encodedId(id)}`),
    method: 'GET',
    ...options,
  })
}

export function fleetTeamCancelJob(
  id: string,
  options: RequestOptions = {},
) {
  return request<FleetTeamJob>({
    url: teamUrl(`jobs/${encodedId(id)}/cancel`),
    method: 'POST',
    data: {},
    retry: false,
    ...options,
  })
}

function postJob<TResult = FleetTeamJobResult>(
  path: string,
  data: unknown,
  options: RequestOptions,
) {
  return request<FleetTeamJobResponse<TResult>>({
    url: teamUrl(path),
    method: 'POST',
    data,
    ...options,
    retry: false,
  })
}

export function fleetTeamDiscover(payload: FleetTeamDiscoverPayload, options: RequestOptions = {}) {
  return postJob<FleetTeamDiscoverResult>('mothers/discover', payload, options)
}

export function fleetTeamCreateMother(payload: FleetTeamMotherCreatePayload, options: RequestOptions = {}) {
  return request<FleetTeamState>({
    url: teamUrl('mothers'),
    method: 'POST',
    data: payload,
    ...options,
    retry: false,
  })
}

export function fleetTeamUpdateMother(
  id: string,
  payload: FleetTeamMotherUpdatePayload,
  options: RequestOptions = {},
) {
  return request<FleetTeamState>({
    url: teamUrl(`mothers/${encodedId(id)}`),
    method: 'PATCH',
    data: payload,
    ...options,
    retry: false,
  })
}

export function fleetTeamDeleteMother(id: string, options: RequestOptions = {}) {
  return request<FleetTeamDeleteMotherResult>({
    url: teamUrl(`mothers/${encodedId(id)}`),
    method: 'DELETE',
    ...options,
    retry: false,
  })
}

export function fleetTeamRecoverMother(
  id: string,
  payload: FleetTeamMotherRecoverPayload,
  options: RequestOptions = {},
) {
  return postJob<FleetTeamRecoverResult>(`mothers/${encodedId(id)}/recover`, payload, options)
}

export function fleetTeamSyncMother(
  id: string,
  payload: { query?: string, allowCredentialLogin?: boolean } = {},
  options: RequestOptions = {},
) {
  return postJob<FleetTeamSyncResult>(`mothers/${encodedId(id)}/sync`, payload, options)
}

export function fleetTeamCheckMother(
  id: string,
  options: RequestOptions = {},
) {
  return postJob<FleetTeamCheckResult>('maintenance/check', { motherId: id }, options)
}

export function fleetTeamCheckAll(options: RequestOptions = {}) {
  return postJob<FleetTeamCheckAllResult>('maintenance/check-all', {}, options)
}

export function fleetTeamGatewaySync(options: RequestOptions = {}) {
  return postJob<FleetTeamGatewaySyncResult>('gateway/sync', {}, options)
}

export function fleetTeamRefillMother(
  id: string,
  options: RequestOptions = {},
) {
  return postJob<FleetTeamRefillResult>('maintenance/refill', { motherId: id }, options)
}

export function fleetTeamRefillAll(options: RequestOptions = {}) {
  return postJob<FleetTeamRefillAllResult>('maintenance/refill-all', {}, options)
}

export function fleetTeamFillMother(
  id: string,
  options: RequestOptions = {},
) {
  return postJob<FleetTeamRefillResult>('maintenance/fill', { motherId: id }, options)
}

export function fleetTeamFillAll(options: RequestOptions = {}) {
  return postJob<FleetTeamRefillAllResult>('maintenance/fill-all', {}, options)
}

export function fleetTeamPromoteMembers(
  id: string,
  ids: string[],
  options: RequestOptions = {},
) {
  return postJob<FleetTeamPromoteResult>(`mothers/${encodedId(id)}/promote-members`, { ids }, options)
}

export function fleetTeamNormalizeOwners(
  id: string,
  options: RequestOptions = {},
) {
  return postJob<FleetTeamNormalizeResult>(`mothers/${encodedId(id)}/owners/normalize`, {}, options)
}

export function fleetTeamKickChild(
  id: string,
  payload: { reason?: string, retryAfter?: string | null } = {},
  options: RequestOptions = {},
) {
  return postJob<FleetTeamKickResult>(`children/${encodedId(id)}/kick`, payload, options)
}

export function fleetTeamCancelInvite(
  id: string,
  payload: FleetTeamCancelInvitePayload = {},
  options: RequestOptions = {},
) {
  return postJob<FleetTeamCancelInviteResult>(`children/${encodedId(id)}/cancel-invite`, payload, options)
}

export function fleetTeamBatchRemoveMembers(
  payload: { motherId: string, members: FleetTeamMemberTarget[], reason?: string },
  options: RequestOptions = {},
) {
  return postJob<FleetTeamBatchRemoveResult>('children/batch-remove-members', payload, options)
}

export function fleetTeamClearMembers(
  payload: { motherIds: string[], reason?: string, confirm: true },
  options: RequestOptions = {},
) {
  return postJob<FleetTeamClearMembersResult>('teams/batch-clear-members', payload, options)
}

export function fleetTeamGetTransferCandidates(options: RequestOptions = {}) {
  return request<FleetTeamTransferCandidates>({
    url: teamUrl('teams/transfer/candidates'),
    method: 'GET',
    ...options,
  })
}

export function fleetTeamTransfer(payload: FleetTeamTransferPayload, options: RequestOptions = {}) {
  return postJob<FleetTeamTransferResult>('teams/transfer', payload, options)
}
