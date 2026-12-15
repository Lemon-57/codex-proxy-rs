export type FleetReauthAccountFilter = 'error' | 'normal' | 'quota_exhausted' | 'disabled' | 'all'

export type FleetReauthAuthFilter
  = | 'all'
    | 'queue'
    | 'auth_success'
    | 'auth_success_disabled'
    | 'email_verification'
    | 'account_banned'
    | 'other_unfinished'
    | 'batch_success'
    | 'batch_unfinished'

export type FleetReauthMetricKey = 'error' | 'queue' | 'batchSuccess' | 'batchUnfinished' | 'readyToEnable'

export interface FleetReauthMetricView {
  key: FleetReauthMetricKey
  label: string
  value: string
  detail: string
  tone: 'error' | 'queue' | 'success' | 'failed' | 'enable'
  active: boolean
}
