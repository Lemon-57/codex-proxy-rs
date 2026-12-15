import type { RequestOptions } from '../request'
import request from '../request'

export interface FleetReauthAccountGroup {
  id: string
  name: string
}

export interface FleetReauthAutomaticStatus {
  code: string
  label: string
  message: string
}

export interface FleetReauthAccountUsage {
  lastUsedAt: string | null
  lastUsedAtDisplay: string | null
  lastUsedAtFullDisplay: string | null
}

export interface FleetReauthAccount {
  automaticStatus: FleetReauthAutomaticStatus | null
  supplier: string | null
  manualExpiresAt: string | null
  manualExpiresAtDisplay: string | null
  usage: FleetReauthAccountUsage
  id: string
  name: string
  email: string | null
  enabled: boolean
  planType: string | null
  status: string
  accessTokenExpiresAt: string | null
  proxy: string | null
  notesValid: boolean
  groups: FleetReauthAccountGroup[]
}

export interface FleetReauthAccountsState {
  accounts: FleetReauthAccount[]
  complete: boolean
}

export interface FleetReauthWorkspaceChoice {
  id: string
}

export interface FleetReauthImportInfo {
  line: number
  email: string
  rtUpdate?: boolean
  nativeStartId?: string
  leaseId?: string
  rtFallbackReason?: string
}

export interface FleetReauthImportLineSchedule {
  concurrencyLimit?: number
  weight?: number
}

export type FleetReauthJobStatus = 'queued' | 'running' | 'success' | 'failed' | 'review' | 'interrupted' | 'cancelled'

export interface FleetReauthJob {
  importInfo?: FleetReauthImportInfo
  implementationVersion?: string
  requestId: string
  accountId: string
  status: FleetReauthJobStatus
  step: string
  message: string
  startedAt: number | null
  finishedAt: number | null
  workspaceChoices: FleetReauthWorkspaceChoice[]
  forceWorkspaceId: string | null
  freeFallback: boolean
  automatic: boolean
  expectedRevision: number | null
  logoutOthers: boolean
  cleanupStarted: boolean
  newAccount: boolean
}

export type FleetReauthFailureCategory = 'email_verification' | 'account_banned' | 'other'

export interface FleetReauthLoginFailureDetail {
  category: FleetReauthFailureCategory
  message: string
  failedAt: number
}

export type FleetReauthOutcomeStatus = 'success' | 'failed' | 'review' | 'interrupted' | 'cancelled'

export interface FleetReauthAccountOutcome {
  requestId: string
  batchId?: string
  status: FleetReauthOutcomeStatus
  step: string
  category?: FleetReauthFailureCategory
  at: number
  automatic?: boolean
  message?: string
}

export interface FleetReauthBatchSummary {
  requestId: string
  submittedAt: number | null
  total: number
  queued: number
  running: number
  success: number
  failed: number
  review: number
  interrupted: number
  cancelled: number
  results: Record<string, string>
}

export interface FleetReauthAutomationState {
  enabled: boolean
  attempts: Record<string, unknown>
}

export interface FleetReauthJobsState {
  jobs: FleetReauthJob[]
  loginFailures?: string[]
  loginFailureDetails?: Record<string, FleetReauthLoginFailureDetail>
  batchSummary?: FleetReauthBatchSummary
  latestOutcomes?: Record<string, FleetReauthAccountOutcome>
  automation?: FleetReauthAutomationState
  concurrency?: number
}

export interface FleetReauthDeletionState extends FleetReauthJobsState {
  deletedAccountIds: string[]
}

export interface FleetReauthEnablementState extends FleetReauthJobsState {
  enabledAccountIds: string[]
}

export interface FleetReauthTickState {
  ok: true
  background: true
}

export interface FleetReauthExecutorStatus {
  standby: boolean
  localOwner: boolean
  expiresAt: number | null
}

export interface FleetReauthTeamAccount {
  id: string
  name: string | null
  email: string | null
  workspaceId: string | null
  enabled: boolean
}

export interface FleetReauthTeamAccountList {
  accounts: FleetReauthTeamAccount[]
}

export interface FleetReauthTeamMember {
  id: string | null
  email: string | null
  name: string | null
  role: string | null
  seatType: string | null
  deactivated: boolean
}

export interface FleetReauthTeamMemberPage {
  members: FleetReauthTeamMember[]
  hasMore: boolean
  pageSize: number
}

export interface FleetReauthTeamMemberRemoval {
  ok: true
  accountId: string
  workspaceId: string
  memberId: string
  status: number
}

const BASE_URL = '/api/admin/fleet/reauth'

function postFleetReauth<T>(path: string, data: unknown, options: RequestOptions) {
  return request<T>({
    url: `${BASE_URL}/${path}`,
    method: 'POST',
    data,
    ...options,
    retry: false,
  })
}

export function fleetReauthImportLine(
  line: string,
  requestId: string,
  groupIds: string[] = [],
  schedule: FleetReauthImportLineSchedule = {},
  options: RequestOptions = {},
) {
  return postFleetReauth<FleetReauthJobsState>(
    'api/import-line',
    {
      line,
      requestId,
      groupIds,
      ...schedule,
    },
    options,
  )
}

export function fleetReauthAccounts(options: RequestOptions = {}) {
  return request<FleetReauthAccountsState>({
    url: `${BASE_URL}/api/accounts`,
    method: 'GET',
    ...options,
  })
}

export function fleetReauthTeamAccounts(options: RequestOptions = {}) {
  return request<FleetReauthTeamAccountList>({
    url: `${BASE_URL}/api/team-accounts`,
    method: 'GET',
    ...options,
  })
}

export function fleetReauthTeamMembers(accountId: string, offset: number, options: RequestOptions = {}) {
  return postFleetReauth<FleetReauthTeamMemberPage>('api/team-members', { accountId, offset }, options)
}

export function fleetReauthRemoveTeamMember(accountId: string, memberId: string, options: RequestOptions = {}) {
  return postFleetReauth<FleetReauthTeamMemberRemoval>(
    'api/team-member-remove',
    { accountId, memberId, confirmation: 'remove_team_member' },
    options,
  )
}

export function fleetReauthAccountErrors(options: RequestOptions = {}) {
  return request<FleetReauthAccountsState>({
    url: `${BASE_URL}/api/accounts-errors`,
    method: 'GET',
    ...options,
  })
}

export function fleetReauthJobs(options: RequestOptions = {}) {
  return request<FleetReauthJobsState>({
    url: `${BASE_URL}/api/jobs`,
    method: 'GET',
    ...options,
  })
}

export function fleetReauthDeleteAccounts(accountIds: string[], options: RequestOptions = {}) {
  return postFleetReauth<FleetReauthDeletionState>('api/delete', { accountIds }, options)
}

export function fleetReauthEnableAccounts(accountIds: string[], options: RequestOptions = {}) {
  return postFleetReauth<FleetReauthEnablementState>(
    'api/enable',
    { accountIds, confirmation: 'enable_verified_accounts' },
    options,
  )
}

export function fleetReauthSubmit(accountIds: string[], requestId: string, options: RequestOptions = {}) {
  return postFleetReauth<FleetReauthJobsState>('api/submit', { accountIds, requestId }, options)
}

export function fleetReauthCancel(requestId: string | null = null, options: RequestOptions = {}) {
  return postFleetReauth<FleetReauthJobsState>('api/cancel', { requestId }, options)
}

export function fleetReauthSetAutomation(enabled: boolean, options: RequestOptions = {}) {
  return postFleetReauth<FleetReauthJobsState>('api/automation', { enabled }, options)
}

export function fleetReauthSetConcurrency(concurrency: number, options: RequestOptions = {}) {
  return postFleetReauth<FleetReauthJobsState>('api/concurrency', { concurrency }, options)
}

export function fleetReauthTick(options: RequestOptions = {}) {
  return postFleetReauth<FleetReauthTickState>('api/tick', {}, options)
}

export function fleetReauthForceSubmit(
  sourceRequestId: string,
  workspaceId: string,
  requestId: string,
  options: RequestOptions = {},
) {
  return postFleetReauth<FleetReauthJobsState>(
    'api/force-submit',
    {
      sourceRequestId,
      workspaceId,
      requestId,
      confirmation: 'replace_workspace_and_disable',
    },
    options,
  )
}

export function fleetReauthFreeFallback(
  sourceRequestId: string,
  requestId: string,
  options: RequestOptions = {},
) {
  return postFleetReauth<FleetReauthJobsState>(
    'api/free-fallback',
    {
      sourceRequestId,
      requestId,
      confirmation: 'fallback_free_and_disable',
    },
    options,
  )
}

export function fleetReauthExecutorStatus(options: RequestOptions = {}) {
  return request<FleetReauthExecutorStatus>({
    url: `${BASE_URL}/api/executor`,
    method: 'GET',
    ...options,
  })
}
