import type { RequestOptions } from '../request'
import request from '../request'

const TEAM_BASE_URL = '/api/admin/fleet/team'
const FLEET_BASE_URL = '/api/admin/fleet'

export type FleetSettingsKickWindow = '5h' | '7d' | 'time'

export interface FleetSettingsTeamSettings {
  autoRefill: boolean
  threshold: number
  checkInterval: number
  kickOnExhausted: boolean
  kickWindow: FleetSettingsKickWindow
  kickAfterHours: number
  promoteJoinedAccounts: boolean
  concurrency: number
}

export interface FleetSettingsGatewaySchedule {
  concurrencyLimit: number
  weight: number
}

export interface FleetSettingsGateway {
  poolGroupId: string | null
  memberGroupId: string | null
  motherGroupId: string | null
  member: FleetSettingsGatewaySchedule
  mother: FleetSettingsGatewaySchedule
}

export type FleetSettingsGatewayPatch = Partial<FleetSettingsGateway>

export type FleetSettingsGatewayRole = 'pool' | 'member' | 'mother'

export interface FleetSettingsGatewayGroup {
  id: string
  name: string
  enabled: boolean
}

export interface FleetSettingsGatewayResolved {
  id: string | null
  name: string | null
  error: string | null
}

export interface FleetSettingsGatewayResolvedGroups {
  pool: FleetSettingsGatewayResolved
  member: FleetSettingsGatewayResolved
  mother: FleetSettingsGatewayResolved
}

export interface FleetSettingsGatewayDefaults {
  pool: string
  member: string
  mother: string
}

export interface FleetSettingsGatewayGroupsResult {
  ok: boolean
  status?: number
  groups: FleetSettingsGatewayGroup[]
  resolved: FleetSettingsGatewayResolvedGroups
  defaults: FleetSettingsGatewayDefaults
}

export interface FleetSettingsGatewayState {
  pool: number
  ready: number
  legacy: number
}

export interface FleetSettingsTeamSettingsWithGateway extends FleetSettingsTeamSettings {
  gateway: FleetSettingsGateway
}

export interface FleetSettingsTeamState {
  version: number
  settings: FleetSettingsTeamSettingsWithGateway
  gateway?: FleetSettingsGatewayState
  teams: Record<string, unknown>[]
  mothers: Record<string, unknown>[]
  children: Record<string, unknown>[]
  updatedAt: string | null
  storageError?: string
}

export interface FleetSettingsTeamSettingsResult {
  settings: FleetSettingsTeamSettingsWithGateway
  state: FleetSettingsTeamState
}

export type FleetSettingsTeamJobStatus = 'queued' | 'running' | 'done' | 'failed'

export interface FleetSettingsTeamJobProgress {
  done: number
  total: number
  message: string
}

export interface FleetSettingsTeamJobResult {
  ok?: boolean
  status?: number | string
  code?: string | null
  message?: string | null
  [key: string]: unknown
}

export interface FleetSettingsTeamJob<TResult = FleetSettingsTeamJobResult> {
  id: string
  kind: string
  label: string
  status: FleetSettingsTeamJobStatus
  createdAt: string | null
  startedAt: string | null
  finishedAt: string | null
  progress: FleetSettingsTeamJobProgress
  partial: boolean
  cancellable?: boolean
  cancelRequested?: boolean
  result: TResult | null
  error: string | null
}

export interface FleetSettingsTeamJobResponse<TResult = FleetSettingsTeamJobResult> {
  job: FleetSettingsTeamJob<TResult>
}

export interface FleetSettingsTeamJobsResponse<TResult = FleetSettingsTeamJobResult> {
  jobs: FleetSettingsTeamJob<TResult>[]
}

export interface FleetSettingsGatewayMigrateResult extends FleetSettingsTeamJobResult {
  poolGroup?: string
  attempted?: number
  loggedIn?: number
  loginFailed?: number
  imported?: number
  importFailed?: number
  skipped?: number
  cancelled?: boolean
  results?: unknown[]
}

export interface FleetSettingsReauthConfig {
  poolUrl?: string
  poolTokenSet: boolean
  mailshopRtApiKeySet: boolean
  mailcomKeySet: boolean
  mailshopRtEmails?: string[]
  concurrency?: number
}

export interface FleetSettingsReauthConfigInput {
  poolUrl: string
  poolToken?: string | null
  mailshopRtApiKey?: string | null
  mailcomKey?: string | null
  mailshopRtEmails: string[]
  concurrency: number
}

export interface FleetSettingsActivation {
  reauth: boolean
  team: boolean
}

export interface FleetSettingsStatus {
  ready: boolean
  runtimeReady: boolean
  reauthActive: boolean
  teamActive: boolean
}

export interface FleetSettingsHistoryItem {
  id: string
  time: string
  action: string
  detail: string
  result: string
  summary?: unknown
  promoted?: unknown
  failed?: unknown
  skipped?: unknown
  flow?: unknown
}

export interface FleetSettingsHistoryPage {
  items: FleetSettingsHistoryItem[]
  page: number
  pageSize: number
  offset: number
  limit: number
  total: number
  totalPages: number
  hasPreviousPage: boolean
  hasNextPage: boolean
}

export type FleetSettingsHistoryResult = FleetSettingsHistoryItem[] | FleetSettingsHistoryPage

export interface FleetSettingsHistoryParams {
  page?: number
  pageSize?: number
  page_size?: number
  offset?: number
  limit?: number
}

export function getFleetSettingsState(options: RequestOptions = {}) {
  return request<FleetSettingsTeamState>({
    url: `${TEAM_BASE_URL}/state`,
    method: 'GET',
    params: { includeHistory: false },
    ...options,
  })
}

export function fleetSettingsUpdateTeam(
  data: FleetSettingsTeamSettings,
  options: RequestOptions = {},
) {
  return request<FleetSettingsTeamSettingsResult>({
    url: `${TEAM_BASE_URL}/settings`,
    method: 'PATCH',
    data,
    ...options,
  })
}

export function fleetSettingsUpdateGateway(
  data: FleetSettingsGatewayPatch,
  options: RequestOptions = {},
) {
  return request<FleetSettingsTeamSettingsResult>({
    url: `${TEAM_BASE_URL}/gateway`,
    method: 'PATCH',
    data,
    ...options,
  })
}

export function getFleetSettingsGatewayGroups(options: RequestOptions = {}) {
  return request<FleetSettingsGatewayGroupsResult>({
    url: `${TEAM_BASE_URL}/gateway/groups`,
    method: 'GET',
    ...options,
  })
}

export function fleetSettingsMigrateLegacy(options: RequestOptions = {}) {
  return request<FleetSettingsTeamJobResponse<FleetSettingsGatewayMigrateResult>>({
    url: `${TEAM_BASE_URL}/gateway/migrate-legacy`,
    method: 'POST',
    data: {},
    retry: false,
    ...options,
  })
}

export function getFleetSettingsTeamJob<TResult = FleetSettingsTeamJobResult>(
  id: string,
  options: RequestOptions = {},
) {
  return request<FleetSettingsTeamJob<TResult>>({
    url: `${TEAM_BASE_URL}/jobs/${encodeURIComponent(id)}`,
    method: 'GET',
    ...options,
  })
}

export function getFleetSettingsTeamJobs<TResult = FleetSettingsTeamJobResult>(
  options: RequestOptions = {},
) {
  return request<FleetSettingsTeamJobsResponse<TResult>>({
    url: `${TEAM_BASE_URL}/jobs`,
    method: 'GET',
    ...options,
  })
}

export function fleetSettingsCancelTeamJob<TResult = FleetSettingsTeamJobResult>(
  id: string,
  options: RequestOptions = {},
) {
  return request<FleetSettingsTeamJob<TResult>>({
    url: `${TEAM_BASE_URL}/jobs/${encodeURIComponent(id)}/cancel`,
    method: 'POST',
    data: {},
    retry: false,
    ...options,
  })
}

export function getFleetSettingsReauthConfig(options: RequestOptions = {}) {
  return request<FleetSettingsReauthConfig>({
    url: `${FLEET_BASE_URL}/config/reauth`,
    method: 'GET',
    ...options,
  })
}

export function fleetSettingsSaveReauthConfig(
  data: FleetSettingsReauthConfigInput,
  options: RequestOptions = {},
) {
  return request<FleetSettingsReauthConfig>({
    url: `${FLEET_BASE_URL}/config/reauth`,
    method: 'POST',
    data,
    ...options,
  })
}

export function getFleetSettingsStatus(options: RequestOptions = {}) {
  return request<FleetSettingsStatus>({
    url: `${FLEET_BASE_URL}/status`,
    method: 'GET',
    ...options,
  })
}

export function getFleetSettingsActivation(options: RequestOptions = {}) {
  return request<FleetSettingsActivation>({
    url: `${FLEET_BASE_URL}/activation`,
    method: 'GET',
    ...options,
  })
}

export function fleetSettingsSaveActivation(
  data: FleetSettingsActivation,
  options: RequestOptions = {},
) {
  return request<FleetSettingsActivation>({
    url: `${FLEET_BASE_URL}/activation`,
    method: 'POST',
    data,
    ...options,
  })
}

export function getFleetSettingsHistory(
  params: FleetSettingsHistoryParams = {},
  options: RequestOptions = {},
) {
  return request<FleetSettingsHistoryResult>({
    url: `${TEAM_BASE_URL}/history`,
    method: 'GET',
    params,
    ...options,
  })
}
