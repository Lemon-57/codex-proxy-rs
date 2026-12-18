import type { SelectOption } from '@codex-proxy/ui'
import type { FleetReauthAccountFilter, FleetReauthAuthFilter, FleetReauthMetricView } from '../utils/types'
import type {
  FleetReauthAccount,
  FleetReauthAccountOutcome,
  FleetReauthBatchSummary,
  FleetReauthExecutorStatus,
  FleetReauthJob,
  FleetReauthJobsState,
  FleetReauthJobStatus,
  FleetReauthLoginFailureDetail,
} from '@/api'
import { computed, onMounted, onUnmounted, ref, watch } from 'vue'
import {
  fleetReauthAccountErrors,
  fleetReauthAccounts,
  fleetReauthCancel,
  fleetReauthDeleteAccounts,
  fleetReauthEnableAccounts,
  fleetReauthExecutorStatus,
  fleetReauthForceSubmit,
  fleetReauthFreeFallback,
  fleetReauthImportLine,
  fleetReauthJobs,
  fleetReauthSetAutomation,
  fleetReauthSetConcurrency,
  fleetReauthSubmit,
  fleetReauthTick,
} from '@/api'
import { ApiError } from '@/api/request'
import { t } from '@/i18n'
import { notification as ZNotification } from '@/plugins/notification'
import { useFleetPages } from '@/stores/modules/fleet-pages'
import { errorMessage, generateRequestId } from '@/utils/operation'
import { FLEET_REAUTH_DELETE_BATCH, FLEET_REAUTH_ENABLE_BATCH, fleetReauthConcurrencyPresets } from '../constants'
import {
  authorizationResult,
  failureCategoryFromMessage,
  failureCategoryLabel,
  isActive,
  isUnfinished,
  needsReauth,
  planKey,
  planLabel,
  resultMessage,
} from '../utils/format'
import {
  importResult,
  importValidationMessage,
  previewImportText,
  visibleImportJobs,
} from '../utils/import'

const ACCOUNT_REFRESH_INTERVAL = 5 * 60 * 1000
const STATUS_POLL_INTERVAL = 15 * 1000

function finishedJobStatus(status: FleetReauthJobStatus): FleetReauthAccountOutcome['status'] | undefined {
  if (status === 'queued' || status === 'running')
    return undefined
  return status
}

export function useReauthManager() {
  const cache = useFleetPages()
  const cachedAccounts = cache.accounts()
  const directory = ref<FleetReauthAccount[]>(cachedAccounts ?? [])
  const syncingIds = ref(new Set<string>())
  // 任务已写回，上一份目录里的异常状态需等新的 RS 读回确认
  const accounts = computed(() => syncingIds.value.size
    ? directory.value.map(account => account.status === 'error' && syncingIds.value.has(account.id)
        ? { ...account, status: 'syncing' }
        : account)
    : directory.value)
  const initialRequest = new AbortController()
  let retryDirectory = false
  let directoryRequest: AbortController | undefined
  const jobs = ref<FleetReauthJob[]>([])
  const selected = ref<string[]>([])
  const confirmedDeletedIds = new Set<string>()
  const accountReadState = ref<'loading' | 'partial' | 'unavailable' | 'ready'>(cachedAccounts ? 'ready' : 'loading')
  const directoryComplete = computed(() => accountReadState.value === 'ready')
  const directoryCompleting = ref(false)
  const directoryWarning = ref('')
  const jobsLoaded = ref(false)
  const batchSummary = ref<FleetReauthBatchSummary | null>(null)
  const latestOutcomes = ref<Record<string, FleetReauthAccountOutcome>>({})
  const loginFailureIds = ref<string[]>([])
  const loginFailureDetails = ref<Record<string, FleetReauthLoginFailureDetail>>({})
  const lastUpdated = ref<number | null>(null)
  const readWarning = ref('')
  const tickWarning = ref('')
  const refreshWarning = computed(() => directoryWarning.value || readWarning.value || tickWarning.value)
  const executorStatus = ref<FleetReauthExecutorStatus | null>(null)
  const executorLoaded = ref(false)
  const executorError = ref(false)
  const loading = ref(false)
  const busy = ref(false)
  const deleting = ref(false)
  const enabling = ref(false)
  const showDeleteConfirm = ref(false)
  const showEnableConfirm = ref(false)
  const showStopConfirm = ref(false)
  const search = ref('')
  const plan = ref('all')
  const accountFilter = ref<FleetReauthAccountFilter>('all')
  const authFilter = ref<FleetReauthAuthFilter>('all')
  const page = ref(1)
  const pageSize = ref(20)
  const automationEnabled = ref(false)
  const automationBusy = ref(false)
  const automationLoaded = ref(false)
  const concurrency = ref(6)
  const concurrencyBusy = ref(false)
  const showImport = ref(false)
  const showImportRecords = ref(false)
  const importText = ref('')
  const importError = ref('')
  const batchId = ref<string | null>(null)
  const batchJobs = ref<FleetReauthJob[]>([])
  const showForce = ref(false)
  const forceTarget = ref<FleetReauthAccount>()
  const forceSource = ref<FleetReauthJob>()
  const showFreeFallback = ref(false)
  const freeFallbackTarget = ref<FleetReauthAccount | null>(null)

  let lastAccountsRead = 0
  let fullAccountsRequest: Promise<void> | null = null
  let jobsRequest: Promise<boolean> | null = null
  let executorRequest: Promise<void> | null = null
  let automationChange = 0
  let concurrencyChange = 0
  let jobsRevision = 0
  let timer: ReturnType<typeof setTimeout> | undefined
  let destroyed = false
  let polling = false
  let ticking = false
  let lastTick = 0
  let lastExecutorRead = 0
  const hasDocument = typeof document !== 'undefined'
  const pageHidden = () => hasDocument && document.visibilityState === 'hidden'

  function notifyUnexpectedError(error: unknown) {
    if (error instanceof ApiError)
      return
    ZNotification.error({
      message: errorMessage(error, t('fleetReauth.errors.operation')),
    })
  }

  function applyAccounts(result: { accounts: FleetReauthAccount[], complete: boolean }) {
    directory.value = result.accounts.filter(account => !confirmedDeletedIds.has(account.id))
    accountReadState.value = result.complete ? 'ready' : 'partial'
    lastAccountsRead = Date.now()
  }

  function readFullAccounts(silent = true): Promise<void> {
    if (fullAccountsRequest)
      return fullAccountsRequest
    directoryCompleting.value = true
    lastAccountsRead = Date.now()
    const revision = cache.revision()
    const controller = new AbortController()
    directoryRequest = controller
    fullAccountsRequest = fleetReauthAccounts({ silent, signal: controller.signal })
      .then((result) => {
        if (destroyed || controller.signal.aborted)
          return
        if (!result.complete)
          throw new Error(t('fleetReauth.table.notComplete'))
        applyAccounts(result)
        syncingIds.value.clear()
        retryDirectory = false
        cache.saveAccounts(directory.value, revision)
        directoryWarning.value = ''
      })
      .catch((error: unknown) => {
        if (controller.signal.aborted)
          return
        if (!destroyed) {
          retryDirectory = true
          syncingIds.value.clear()
          if (accountReadState.value === 'loading')
            accountReadState.value = 'unavailable'
          directoryWarning.value = t('fleetReauth.table.directoryReadFailed', {
            message: errorMessage(error, t('fleetReauth.errors.operation')),
          })
        }
        throw error
      })
      .finally(() => {
        if (controller === directoryRequest) {
          directoryCompleting.value = false
          fullAccountsRequest = null
          directoryRequest = undefined
        }
      })
    return fullAccountsRequest
  }

  async function readAccounts() {
    if (destroyed)
      return
    cache.invalidate()
    initialRequest.abort()
    directoryRequest?.abort()
    fullAccountsRequest = null
    await readFullAccounts(true)
  }

  const latestByAccount = computed(() => {
    const map = new Map<string, FleetReauthJob>()
    for (const job of jobs.value) {
      if (job.accountId)
        map.set(job.accountId, job)
    }
    return map
  })

  const latestFinishedJobByAccount = computed(() => {
    const map = new Map<string, FleetReauthJob>()
    for (const job of jobs.value) {
      if (!job.accountId || isActive(job) || !finishedJobStatus(job.status))
        continue
      if (job.status === 'cancelled' && job.startedAt == null && map.has(job.accountId))
        continue
      const previous = map.get(job.accountId)
      const currentAt = job.finishedAt ?? job.startedAt ?? 0
      const previousAt = previous
        ? (previous.finishedAt ?? previous.startedAt ?? 0)
        : -1
      if (!previous || currentAt >= previousAt)
        map.set(job.accountId, job)
    }
    return map
  })

  const latestJobOf = (account: FleetReauthAccount) => latestByAccount.value.get(account.id)

  function outcomeOf(account: FleetReauthAccount): FleetReauthAccountOutcome | undefined {
    const persisted = latestOutcomes.value[account.id]
    const endedJob = latestFinishedJobByAccount.value.get(account.id)
    const endedStatus = endedJob
      ? finishedJobStatus(endedJob.status)
      : undefined
    if (endedJob && endedStatus) {
      const endedAt = endedJob.finishedAt ?? endedJob.startedAt ?? 0
      if (!persisted || endedAt > persisted.at || (endedAt === persisted.at && endedJob.requestId !== persisted.requestId)) {
        return {
          requestId: endedJob.requestId,
          batchId: endedJob.requestId.split(':', 1).at(0) ?? endedJob.requestId,
          status: endedStatus,
          step: endedJob.step,
          category: endedJob.status === 'failed'
            ? failureCategoryFromMessage(endedJob.message)
            : undefined,
          at: endedAt,
          automatic: endedJob.automatic,
          message: endedJob.status === 'success'
            ? ''
            : endedJob.message,
        }
      }
    }
    return persisted
  }

  const failureOf = (account: FleetReauthAccount) => loginFailureDetails.value[account.id]

  function effectiveFailureCategory(account: FleetReauthAccount) {
    if (account.status === 'normal')
      return null
    const outcome = outcomeOf(account)
    if (outcome) {
      if (outcome.status === 'success')
        return null
      if (outcome.status === 'failed')
        return outcome.category || failureCategoryFromMessage(outcome.message)
      if (outcome.status === 'review' || outcome.status === 'interrupted')
        return 'other'
    }
    const legacy = failureOf(account)
    if (legacy && loginFailureIds.value.includes(account.id))
      return legacy.category
    return null
  }

  function loginFailed(account: FleetReauthAccount) {
    return effectiveFailureCategory(account) !== null
  }

  function failureLabel(account: FleetReauthAccount) {
    const category = effectiveFailureCategory(account) ?? failureOf(account)?.category
    return failureCategoryLabel(category)
  }

  function failureMessage(account: FleetReauthAccount) {
    const outcome = outcomeOf(account)
    if (outcome && outcome.status !== 'success' && outcome.message)
      return resultMessage({ message: outcome.message })
    return resultMessage({
      message: failureOf(account)?.message || t('fleetReauth.accountResult.missingFailureReason'),
    })
  }

  function isAuthSuccess(account: FleetReauthAccount) {
    return outcomeOf(account)?.status === 'success'
  }

  function isAuthSuccessDisabled(account: FleetReauthAccount) {
    return !account.enabled && account.status !== 'syncing' && account.status !== 'error' && isAuthSuccess(account)
  }

  const concurrencyOptions = computed<SelectOption<string>[]>(() => {
    const values = fleetReauthConcurrencyPresets.includes(concurrency.value)
      ? fleetReauthConcurrencyPresets
      : [...fleetReauthConcurrencyPresets, concurrency.value].sort((left, right) => left - right)
    return values.map(value => ({
      value: String(value),
      label: t('fleetReauth.settings.concurrencyOption', { count: value }),
    }))
  })

  async function setConcurrency(nextValue: number) {
    if (concurrencyBusy.value || busy.value || !Number.isInteger(nextValue) || nextValue < 1 || nextValue > 16 || nextValue === concurrency.value)
      return
    concurrencyChange += 1
    concurrencyBusy.value = true
    try {
      const state = await fleetReauthSetConcurrency(nextValue)
      if (state.concurrency !== nextValue)
        throw new Error(t('fleetReauth.notifications.concurrencyMismatch'))
      concurrency.value = state.concurrency
      receiveState(state)
      ZNotification.success({
        message: t('fleetReauth.notifications.concurrencyUpdated', { count: nextValue }),
      })
    }
    catch (error) {
      notifyUnexpectedError(error)
      try {
        const state = await fleetReauthJobs({ silent: true })
        if (state.concurrency !== undefined)
          concurrency.value = state.concurrency
        receiveState(state)
      }
      catch {}
    }
    finally {
      concurrencyBusy.value = false
    }
  }

  const concurrencySelection = computed({
    get: () => String(concurrency.value),
    set: (value: string) => {
      const parsed = Number(value)
      if (Number.isInteger(parsed))
        void setConcurrency(parsed)
    },
  })

  async function setAutomation(enabled: boolean) {
    if (automationBusy.value || !automationLoaded.value || busy.value)
      return
    automationChange += 1
    automationBusy.value = true
    try {
      const state = await fleetReauthSetAutomation(enabled)
      if (!state.automation || state.automation.enabled !== enabled)
        throw new Error(t('fleetReauth.notifications.automationMismatch'))
      automationEnabled.value = state.automation.enabled
      automationLoaded.value = true
      receiveState(state)
    }
    catch (error) {
      notifyUnexpectedError(error)
      try {
        const state = await fleetReauthJobs({ silent: true })
        if (!state.automation)
          throw new Error(t('fleetReauth.notifications.automationMismatch'))
        automationEnabled.value = state.automation.enabled
        automationLoaded.value = true
        receiveState(state)
      }
      catch (readError) {
        notifyUnexpectedError(readError)
      }
    }
    finally {
      automationBusy.value = false
    }
  }

  function openImport() {
    if (busy.value)
      return
    importText.value = ''
    importError.value = ''
    showImport.value = true
  }

  function closeImport() {
    if (busy.value)
      return
    importText.value = ''
    importError.value = ''
    showImport.value = false
  }

  async function submitImport() {
    if (busy.value)
      return
    const preview = previewImportText(importText.value)
    if (!preview.ok) {
      importError.value = importValidationMessage(preview.issue)
      return
    }

    const requestId = generateRequestId()
    cache.invalidate()
    busy.value = true
    importError.value = ''
    batchId.value = requestId
    batchJobs.value = []
    let line: string = preview.normalized
    importText.value = ''
    try {
      const state = await fleetReauthImportLine(line, requestId)
      receiveState(state)
      showImport.value = false
      showImportRecords.value = true
      ZNotification.success({
        message: t('fleetReauth.importDialog.importQueued'),
      })
      if (['batch_success', 'batch_unfinished'].includes(authFilter.value)) {
        accountFilter.value = 'error'
        authFilter.value = 'all'
      }
      try {
        await fleetReauthTick({ silent: true })
      }
      catch (error) {
        tickWarning.value = t('fleetReauth.table.tickFailed', {
          message: errorMessage(error, t('fleetReauth.errors.operation')),
        })
      }
    }
    catch (error) {
      importError.value = `${errorMessage(error, t('fleetReauth.errors.operation'))} · ${t('fleetReauth.importDialog.notResubmitted')}`
      notifyUnexpectedError(error)
      try {
        receiveState(await fleetReauthJobs({ silent: true }))
      }
      catch {}
    }
    finally {
      line = ''
      try {
        await readAccounts()
      }
      catch {}
      busy.value = false
    }
  }

  watch(showImport, (open) => {
    if (!open) {
      importText.value = ''
      importError.value = ''
    }
  })
  watch(importText, () => {
    if (importError.value)
      importError.value = ''
  })

  const batchByAccount = computed(() => new Map(batchJobs.value.map(job => [job.accountId, job])))

  function jobOf(account: FleetReauthAccount) {
    const job = latestByAccount.value.get(account.id)
    if (account.status === 'normal' && !isActive(job) && isUnfinished(job))
      return undefined
    return job && (isActive(job) || isUnfinished(job) || job.automatic)
      ? job
      : undefined
  }

  function resultOf(account: FleetReauthAccount) {
    const latest = latestByAccount.value.get(account.id)
    if (isActive(latest))
      return latest
    const batchJob = batchByAccount.value.get(account.id)
    if (batchJob)
      return batchJob
    return jobOf(account)
  }

  function ready(account: FleetReauthAccount) {
    return account.status !== 'syncing' && account.notesValid && !!account.proxy && !isActive(jobOf(account))
  }

  function enableable(account: FleetReauthAccount) {
    return !account.enabled && account.status !== 'syncing' && account.status !== 'error' && !!account.proxy && !isActive(latestJobOf(account))
  }

  function canForce(account: FleetReauthAccount) {
    const job = jobOf(account)
    return ready(account)
      && job?.status === 'failed'
      && job.step === 'workspace'
      && !!job.workspaceChoices?.length
  }

  function openForce(account: FleetReauthAccount) {
    forceTarget.value = account
    forceSource.value = jobOf(account)
    showForce.value = true
  }

  function canFreeFallback(account: FleetReauthAccount) {
    const job = jobOf(account)
    return ready(account)
      && job?.status === 'failed'
      && job.step === 'workspace'
      && !job.workspaceChoices?.length
  }

  function requestFreeFallback(account: FleetReauthAccount) {
    if (busy.value || !canFreeFallback(account))
      return
    freeFallbackTarget.value = account
    showFreeFallback.value = true
  }

  async function confirmFreeFallback() {
    const target = freeFallbackTarget.value
    if (!target || busy.value)
      return
    const source = jobOf(target)
    if (!source || !canFreeFallback(target)) {
      showFreeFallback.value = false
      return
    }
    const requestId = generateRequestId()
    cache.invalidate()
    busy.value = true
    batchId.value = requestId
    batchJobs.value = []
    if (['batch_success', 'batch_unfinished'].includes(authFilter.value)) {
      accountFilter.value = 'error'
      authFilter.value = 'all'
    }
    try {
      receiveState(await fleetReauthFreeFallback(source.requestId, requestId))
      try {
        await fleetReauthTick({ silent: true })
      }
      catch (error) {
        tickWarning.value = t('fleetReauth.table.tickFailed', {
          message: errorMessage(error, t('fleetReauth.errors.operation')),
        })
      }
      receiveState(await fleetReauthJobs({ silent: true }))
    }
    catch (error) {
      notifyUnexpectedError(error)
      try {
        receiveState(await fleetReauthJobs({ silent: true }))
      }
      catch {}
    }
    finally {
      showFreeFallback.value = false
      busy.value = false
    }
  }

  async function submitForce(workspaceId: string) {
    const source = forceSource.value
    if (!source || !workspaceId || busy.value)
      return
    const requestId = generateRequestId()
    cache.invalidate()
    busy.value = true
    try {
      const result = await fleetReauthForceSubmit(source.requestId, workspaceId, requestId)
      batchId.value = requestId
      batchJobs.value = []
      receiveState(result)
      showForce.value = false
      if (['batch_success', 'batch_unfinished'].includes(authFilter.value)) {
        accountFilter.value = 'error'
        authFilter.value = 'all'
      }
      try {
        await fleetReauthTick({ silent: true })
      }
      catch (error) {
        tickWarning.value = t('fleetReauth.table.tickFailed', {
          message: errorMessage(error, t('fleetReauth.errors.operation')),
        })
      }
    }
    catch (error) {
      notifyUnexpectedError(error)
      try {
        receiveState(await fleetReauthJobs({ silent: true }))
      }
      catch {}
    }
    finally {
      busy.value = false
    }
  }

  function redetectForce() {
    const target = forceTarget.value
    showForce.value = false
    if (target)
      void submit([target])
  }

  const active = computed(() => jobs.value.filter(isActive).length)
  const success = computed(() => batchSummary.value
    ? batchSummary.value.success
    : batchJobs.value.filter(job => job.status === 'success').length)
  const failed = computed(() => batchSummary.value
    ? batchSummary.value.failed + batchSummary.value.review + batchSummary.value.interrupted
    : batchJobs.value.filter(isUnfinished).length)
  const eligibleCount = computed(() => accounts.value.filter(needsReauth).length)
  const readyToEnableCount = computed(() => accounts.value.filter(isAuthSuccessDisabled).length)
  const rsErrorDisplay = computed(() => {
    if (accountReadState.value === 'unavailable')
      return '—'
    return accountReadState.value === 'loading'
      ? '…'
      : String(eligibleCount.value)
  })
  const activeDisplay = computed(() => !jobsLoaded.value
    ? '…'
    : String(active.value))
  const successDisplay = computed(() => !jobsLoaded.value
    ? '…'
    : String(success.value))
  const failedDisplay = computed(() => !jobsLoaded.value
    ? '…'
    : String(failed.value))
  const readyToEnableDisplay = computed(() => {
    if (directoryComplete.value && jobsLoaded.value)
      return String(readyToEnableCount.value)
    return directoryWarning.value ? '—' : '…'
  })

  const queueSummary = computed(() => {
    if (!jobsLoaded.value)
      return ''
    if (!active.value)
      return t('fleetReauth.metrics.queueSummaryIdle')
    const running = jobs.value.filter(job => job.status === 'running').length
    return t('fleetReauth.metrics.queueSummaryActive', {
      running,
      queued: Math.max(0, active.value - running),
    })
  })

  const counters = computed<FleetReauthMetricView[]>(() => [
    {
      key: 'error',
      label: t('fleetReauth.metrics.rsErrors'),
      value: rsErrorDisplay.value,
      tone: 'error',
      active: accountFilter.value === 'error' && authFilter.value === 'all',
      detail: t('fleetReauth.metrics.rsErrorsDetail'),
    },
    {
      key: 'queue',
      label: t('fleetReauth.metrics.authQueue'),
      value: activeDisplay.value,
      tone: 'queue',
      active: authFilter.value === 'queue',
      detail: queueSummary.value || t('fleetReauth.metrics.authQueueDetail'),
    },
    {
      key: 'batchSuccess',
      label: t('fleetReauth.metrics.batchSuccess'),
      value: successDisplay.value,
      tone: 'success',
      active: authFilter.value === 'batch_success',
      detail: t('fleetReauth.metrics.batchSuccessDetail'),
    },
    {
      key: 'batchUnfinished',
      label: t('fleetReauth.metrics.batchUnfinished'),
      value: failedDisplay.value,
      tone: 'failed',
      active: authFilter.value === 'batch_unfinished',
      detail: t('fleetReauth.metrics.batchUnfinishedDetail'),
    },
    {
      key: 'readyToEnable',
      label: t('fleetReauth.metrics.readyToEnable'),
      value: readyToEnableDisplay.value,
      tone: 'enable',
      active: authFilter.value === 'auth_success_disabled',
      detail: t('fleetReauth.metrics.readyToEnableDetail'),
    },
  ])

  const batchProgressText = computed(() => {
    const summary = batchSummary.value
    if (!summary || summary.queued + summary.running <= 0)
      return ''
    const unfinished = summary.failed + summary.review + summary.interrupted
    return t('fleetReauth.batchProgress.active', {
      finished: summary.success + unfinished + summary.cancelled,
      total: summary.total,
      success: summary.success,
      unfinished,
      cancelled: summary.cancelled,
      running: summary.running,
      queued: summary.queued,
    })
  })

  const planOptions = computed<SelectOption<string>[]>(() => [
    {
      value: 'all',
      label: t('fleetReauth.filters.allPlans'),
    },
    ...Array.from(new Set(accounts.value.map(account => planKey(account.planType))))
      .sort()
      .map(value => ({
        value,
        label: planLabel(value),
      })),
  ])

  const accountStatusOptions = computed<SelectOption<string>[]>(() => [
    {
      value: 'error',
      label: t('fleetReauth.filters.accountStatusError'),
    },
    {
      value: 'normal',
      label: t('fleetReauth.filters.accountStatusNormal'),
    },
    {
      value: 'quota_exhausted',
      label: t('fleetReauth.filters.accountStatusQuotaExhausted'),
    },
    {
      value: 'disabled',
      label: t('fleetReauth.filters.accountStatusDisabled'),
    },
    {
      value: 'all',
      label: t('fleetReauth.filters.accountStatusAll'),
    },
  ])

  const authStatusOptions = computed<SelectOption<string>[]>(() => [
    {
      value: 'all',
      label: t('fleetReauth.filters.authAll'),
    },
    {
      value: 'queue',
      label: t('fleetReauth.filters.authQueue'),
    },
    {
      value: 'auth_success_disabled',
      label: t('fleetReauth.filters.authSuccessDisabled'),
    },
    {
      value: 'auth_success',
      label: t('fleetReauth.filters.authSuccess'),
    },
    {
      value: 'email_verification',
      label: t('fleetReauth.filters.authEmailVerification'),
    },
    {
      value: 'account_banned',
      label: t('fleetReauth.filters.authAccountBanned'),
    },
    {
      value: 'other_unfinished',
      label: t('fleetReauth.filters.authOtherUnfinished'),
    },
  ])

  const accountSelection = computed({
    get: () => accountFilter.value,
    set: (value: string) => {
      if (accountStatusOptions.value.some(option => option.value === value))
        accountFilter.value = value as FleetReauthAccountFilter
    },
  })

  const authSelection = computed({
    get: () => authStatusOptions.value.some(option => option.value === authFilter.value)
      ? authFilter.value
      : '',
    set: (value: string) => {
      if (!authStatusOptions.value.some(option => option.value === value))
        return
      if (value !== 'all' && accountFilter.value === 'error')
        accountFilter.value = 'all'
      authFilter.value = value as FleetReauthAuthFilter
    },
  })

  const authPlaceholder = computed(() => {
    if (authFilter.value === 'batch_success')
      return t('fleetReauth.filters.authPlaceholderBatchSuccess')
    if (authFilter.value === 'batch_unfinished')
      return t('fleetReauth.filters.authPlaceholderBatchUnfinished')
    return t('fleetReauth.filters.authPlaceholderDefault')
  })

  const requiresFullDirectory = computed(() => accountFilter.value !== 'error' || authFilter.value !== 'all')
  const directoryActionsReady = computed(() => directoryComplete.value || (accountReadState.value === 'partial' && !requiresFullDirectory.value))
  const directoryPartialWarning = computed(() => {
    if (directoryCompleting.value && !directoryComplete.value && requiresFullDirectory.value)
      return t('fleetReauth.table.directoryPartial')
    return ''
  })

  function matchesAccountFilter(account: FleetReauthAccount) {
    if (accountFilter.value === 'all')
      return true
    if (accountFilter.value === 'error')
      return needsReauth(account)
    if (accountFilter.value === 'disabled')
      return !account.enabled
    return account.enabled && account.status === accountFilter.value
  }

  function matchesBatchResult(account: FleetReauthAccount, mode: 'success' | 'unfinished') {
    const summary = batchSummary.value
    if (summary) {
      const status = summary.results[account.id]
      if (mode === 'success')
        return status === 'success'
      return status === 'failed' || status === 'review' || status === 'interrupted'
    }
    const batchJob = batchByAccount.value.get(account.id)
    return mode === 'success'
      ? batchJob?.status === 'success'
      : isUnfinished(batchJob)
  }

  function matchesAuthFilter(account: FleetReauthAccount) {
    switch (authFilter.value) {
      case 'all':
        return true
      case 'queue':
        return isActive(latestJobOf(account))
      case 'auth_success':
        return isAuthSuccess(account)
      case 'auth_success_disabled':
        return isAuthSuccessDisabled(account)
      case 'batch_success':
        return matchesBatchResult(account, 'success')
      case 'batch_unfinished':
        return matchesBatchResult(account, 'unfinished')
      case 'email_verification':
        return effectiveFailureCategory(account) === 'email_verification'
      case 'account_banned':
        return effectiveFailureCategory(account) === 'account_banned'
      case 'other_unfinished':
        return effectiveFailureCategory(account) === 'other'
    }
  }

  const filtered = computed(() => accounts.value.filter((account) => {
    if (plan.value !== 'all' && planKey(account.planType) !== plan.value)
      return false
    const query = search.value.trim().toLowerCase()
    if (query && !`${account.id} ${account.name} ${account.email || ''} ${account.proxy || ''} ${account.groups.map(group => group.name).join(' ')}`.toLowerCase().includes(query))
      return false
    return matchesAccountFilter(account) && matchesAuthFilter(account)
  }))

  const visible = computed(() => filtered.value.slice((page.value - 1) * pageSize.value, page.value * pageSize.value))

  const accountEmptyText = computed(() => {
    if (loading.value)
      return t('fleetReauth.table.readingAccounts')
    if (!directoryComplete.value && directoryCompleting.value)
      return t('fleetReauth.table.completingAccounts')
    if (!directoryActionsReady.value)
      return t('fleetReauth.table.directoryUnavailable')
    return t('fleetReauth.table.empty')
  })

  const pageCandidates = computed(() => visible.value)
  const selectedIds = computed(() => new Set(selected.value))
  const selectedRowKeys = computed(() => [...selected.value])
  const pageSelected = computed(() => !!pageCandidates.value.length && pageCandidates.value.every(account => selectedIds.value.has(account.id)))
  const pageIndeterminate = computed(() => !pageSelected.value && pageCandidates.value.some(account => selectedIds.value.has(account.id)))
  const allSelected = computed(() => !!filtered.value.length && filtered.value.every(account => selectedIds.value.has(account.id)))
  const allIndeterminate = computed(() => !allSelected.value && filtered.value.some(account => selectedIds.value.has(account.id)))
  const chosen = computed(() => filtered.value.filter(account => selectedIds.value.has(account.id)))
  const reauthChosen = computed(() => chosen.value.filter(ready))
  const enableChosen = computed(() => chosen.value.filter(enableable))
  const enableTargets = computed(() => enableChosen.value.slice(0, FLEET_REAUTH_ENABLE_BATCH))

  watch([
    search,
    plan,
    accountFilter,
    authFilter,
  ], () => {
    selected.value = []
    page.value = 1
  }, { flush: 'sync' })
  watch(pageSize, () => {
    page.value = 1
  })
  watch(filtered, (rows) => {
    if (selected.value.length && chosen.value.length !== selected.value.length)
      selected.value = chosen.value.map(account => account.id)
    page.value = Math.min(page.value, Math.max(1, Math.ceil(rows.length / pageSize.value)))
  })

  function updateSelection(ids: string[], checked: boolean) {
    if (busy.value || !directoryActionsReady.value)
      return
    const next = new Set(selected.value)
    for (const id of ids) {
      if (checked)
        next.add(id)
      else
        next.delete(id)
    }
    selected.value = [...next]
  }

  function selectOne(id: string, checked: boolean) {
    updateSelection([id], checked)
  }

  function selectPage(checked: boolean) {
    updateSelection(pageCandidates.value.map(account => account.id), checked)
  }

  function selectAll(checked: boolean) {
    updateSelection(filtered.value.map(account => account.id), checked)
  }

  function clearSelection() {
    if (!busy.value)
      selected.value = []
  }

  function receiveJobs(next: FleetReauthJob[]) {
    jobs.value = next
    jobsLoaded.value = true
    lastUpdated.value = Date.now()
    if (batchId.value) {
      const records = new Map(batchJobs.value.map(job => [job.requestId, job]))
      for (const job of next) {
        if (job.requestId.startsWith(`${batchId.value}:`))
          records.set(job.requestId, job)
      }
      batchJobs.value = [
        ...records.values(),
      ]
    }
  }

  function receiveState(state: FleetReauthJobsState, updateConcurrency = true) {
    if (destroyed)
      return false
    const previousBatch = batchSummary.value
    const previousJobs = new Map(jobs.value.map(job => [job.requestId, job.status]))
    const ended = jobsLoaded.value
      ? state.jobs.filter(job => !isActive(job) && previousJobs.get(job.requestId) !== job.status)
      : []
    const written = new Set(ended.filter(job => job.accountId && job.status === 'success').map(job => job.accountId))
    // 快速完成的任务可能跨过两次轮询，汇总和逐账号结果也要参与判断
    const summary = state.batchSummary
    if (summary) {
      for (const [id, status] of Object.entries(summary.results)) {
        if (status === 'success' && (summary.requestId !== previousBatch?.requestId || previousBatch.results[id] !== 'success'))
          written.add(id)
      }
    }
    if (jobsLoaded.value) {
      for (const [id, outcome] of Object.entries(state.latestOutcomes ?? {})) {
        const previous = latestOutcomes.value[id]
        if (outcome.status === 'success' && (!previous || outcome.at > previous.at || (outcome.requestId === previous.requestId && previous.status !== 'success')))
          written.add(id)
      }
    }
    const firstRead = !jobsLoaded.value
    jobsRevision += 1
    if (state.loginFailures !== undefined)
      loginFailureIds.value = state.loginFailures
    if (state.loginFailureDetails !== undefined)
      loginFailureDetails.value = state.loginFailureDetails
    if (state.batchSummary !== undefined)
      batchSummary.value = state.batchSummary
    if (state.latestOutcomes !== undefined)
      latestOutcomes.value = state.latestOutcomes
    if (updateConcurrency && state.concurrency !== undefined && !concurrencyBusy.value)
      concurrency.value = state.concurrency
    receiveJobs(state.jobs)
    if (firstRead) {
      // 首次进入时只覆盖尚未刷新的缓存，历史成功不能掩盖最新异常
      if (fullAccountsRequest && cachedAccounts) {
        for (const id of written)
          syncingIds.value.add(id)
      }
      return false
    }
    if (!written.size && !ended.length)
      return false
    for (const id of written)
      syncingIds.value.add(id)
    selected.value = selected.value.filter(id => !written.has(id))
    void readAccounts().catch(() => undefined)
    return true
  }

  function readJobStatus(silent = true): Promise<boolean> {
    if (jobsRequest)
      return jobsRequest
    const revision = jobsRevision
    const settingChange = automationChange
    const currentConcurrencyChange = concurrencyChange
    jobsRequest = fleetReauthJobs({ silent })
      .then((state) => {
        if (destroyed || busy.value || revision !== jobsRevision)
          return false
        if (state.automation && !automationBusy.value && settingChange === automationChange) {
          automationEnabled.value = state.automation.enabled
          automationLoaded.value = true
        }
        readWarning.value = ''
        return receiveState(state, currentConcurrencyChange === concurrencyChange)
      })
      .catch((error: unknown) => {
        if (!destroyed && revision === jobsRevision) {
          readWarning.value = t('fleetReauth.table.jobsReadFailed', {
            message: errorMessage(error, t('fleetReauth.errors.operation')),
          })
        }
        return false
      })
      .finally(() => {
        jobsRequest = null
      })
    return jobsRequest
  }

  function readExecutorStatus() {
    if (executorRequest)
      return executorRequest
    lastExecutorRead = Date.now()
    executorRequest = fleetReauthExecutorStatus({ silent: true })
      .then((status) => {
        if (destroyed)
          return
        executorStatus.value = status
        executorLoaded.value = true
        executorError.value = false
      })
      .catch(() => {
        if (!destroyed) {
          executorLoaded.value = true
          executorError.value = true
        }
      })
      .finally(() => {
        executorRequest = null
      })
    return executorRequest
  }

  function showResults(value: FleetReauthMetricView['key']) {
    search.value = ''
    plan.value = 'all'
    page.value = 1
    if (value === 'error') {
      accountFilter.value = 'error'
      authFilter.value = 'all'
      return
    }
    accountFilter.value = 'all'
    if (value === 'queue')
      authFilter.value = 'queue'
    else if (value === 'batchSuccess')
      authFilter.value = 'batch_success'
    else if (value === 'batchUnfinished')
      authFilter.value = 'batch_unfinished'
    else
      authFilter.value = 'auth_success_disabled'
  }

  const recentImports = computed(() => visibleImportJobs(jobs.value))
  const importEntries = computed(() => recentImports.value.map(job => ({
    job,
    view: importResult(
      job,
      accounts.value,
      latestByAccount.value.get(job.accountId),
      accountReadState.value,
    ),
  })))
  const activeImportCount = computed(() => recentImports.value.filter(isActive).length)
  const importsActive = computed(() => activeImportCount.value > 0)

  const authorizationRows = computed(() => new Map(visible.value.map((account) => {
    const job = resultOf(account)
    const hasFailure = loginFailed(account)
    const failure = hasFailure
      ? {
          label: failureLabel(account),
          message: failureMessage(account),
          failedAt: failureOf(account)?.failedAt ?? 0,
        }
      : undefined
    const view = authorizationResult(account, job, failure, outcomeOf(account))
    const detail = view.detail
      || (account.status !== 'normal' && !job && !hasFailure
        ? account.automaticStatus?.message
        : '')
      || ''
    const source = job && (view.history || !hasFailure || isActive(job))
      ? job.importInfo
        ? t('fleetReauth.table.importSource')
        : job.newAccount
          ? t('fleetReauth.table.newAccountSource')
          : job.automatic
            ? t('fleetReauth.table.autoSource')
            : t('fleetReauth.table.manualSource')
      : ''
    return [
      account.id,
      { ...view, detail, source },
    ] as const
  })))

  function authorizationView(account: FleetReauthAccount) {
    return authorizationRows.value.get(account.id) ?? {
      label: t('fleetReauth.accountResult.neverRun'),
      tone: '',
      history: '',
      detail: '',
      time: null,
      timeLabel: '',
      source: '',
    }
  }

  async function refreshAfterMutation() {
    try {
      await readAccounts()
    }
    catch {}
    try {
      receiveState(await fleetReauthJobs({ silent: true }))
    }
    catch (error) {
      readWarning.value = t('fleetReauth.table.jobsReadFailed', {
        message: errorMessage(error, t('fleetReauth.errors.operation')),
      })
    }
  }

  function requestDeleteSelected() {
    if (busy.value || !directoryActionsReady.value || !chosen.value.length)
      return
    showDeleteConfirm.value = true
  }

  function closeDeleteConfirm() {
    if (!busy.value)
      showDeleteConfirm.value = false
  }

  async function confirmDeleteSelected() {
    if (destroyed || busy.value || !directoryActionsReady.value || !chosen.value.length)
      return
    const ids = [
      ...new Set(chosen.value.map(account => account.id)),
    ]
    let confirmedCount = 0
    cache.invalidate()
    busy.value = true
    deleting.value = true
    try {
      while (confirmedCount < ids.length) {
        if (destroyed)
          break
        const batch = ids.slice(confirmedCount, confirmedCount + FLEET_REAUTH_DELETE_BATCH)
        const batchIds = new Set(batch)
        const result = await fleetReauthDeleteAccounts(batch)
        if (result.deletedAccountIds.length !== batch.length || result.deletedAccountIds.some(id => !batchIds.has(id)))
          throw new Error(t('fleetReauth.notifications.deleteMismatch'))
        for (const id of batch)
          confirmedDeletedIds.add(id)
        directory.value = directory.value.filter(account => !batchIds.has(account.id))
        selected.value = selected.value.filter(id => !batchIds.has(id))
        batchJobs.value = batchJobs.value.filter(job => !batchIds.has(job.accountId))
        receiveState(result)
        if (forceTarget.value && batchIds.has(forceTarget.value.id))
          showForce.value = false
        confirmedCount += batch.length
      }
      if (!destroyed) {
        ZNotification.success({
          message: t('fleetReauth.notifications.deleteCompleted', { count: confirmedCount }),
        })
      }
    }
    catch (error) {
      notifyUnexpectedError(error)
      if (confirmedCount > 0) {
        ZNotification.warning({
          message: t('fleetReauth.notifications.deletePartial', { confirmed: confirmedCount }),
        })
      }
    }
    finally {
      showDeleteConfirm.value = false
      await refreshAfterMutation()
      busy.value = false
      deleting.value = false
    }
  }

  function requestEnableSelected() {
    if (busy.value || !directoryActionsReady.value || !enableTargets.value.length)
      return
    showEnableConfirm.value = true
  }

  function closeEnableConfirm() {
    if (!busy.value)
      showEnableConfirm.value = false
  }

  async function confirmEnableSelected() {
    if (busy.value || !directoryActionsReady.value || !enableTargets.value.length)
      return
    const ids = enableTargets.value.map(account => account.id)
    const remaining = Math.max(0, enableChosen.value.length - ids.length)
    cache.invalidate()
    busy.value = true
    enabling.value = true
    try {
      const result = await fleetReauthEnableAccounts(ids)
      if (result.enabledAccountIds.length !== ids.length || result.enabledAccountIds.some(id => !ids.includes(id)))
        throw new Error(t('fleetReauth.notifications.enableMismatch'))
      showEnableConfirm.value = false
      selected.value = selected.value.filter(id => !ids.includes(id))
      receiveState(result)
      ZNotification.success({
        message: remaining
          ? t('fleetReauth.notifications.enableCompletedRemaining', { count: ids.length, remaining })
          : t('fleetReauth.notifications.enableCompleted', { count: ids.length }),
      })
    }
    catch (error) {
      notifyUnexpectedError(error)
    }
    finally {
      await refreshAfterMutation()
      busy.value = false
      enabling.value = false
    }
  }

  function requestStopQueue() {
    if (busy.value || !active.value)
      return
    showStopConfirm.value = true
  }

  async function cancel(job?: FleetReauthJob) {
    if (busy.value)
      return
    cache.invalidate()
    busy.value = true
    try {
      receiveState(await fleetReauthCancel(job?.requestId ?? null))
      try {
        const state = await fleetReauthJobs({ silent: true })
        if (state.automation) {
          automationEnabled.value = state.automation.enabled
          automationLoaded.value = true
        }
        receiveState(state)
      }
      catch (error) {
        readWarning.value = t('fleetReauth.table.jobsReadFailed', {
          message: errorMessage(error, t('fleetReauth.errors.operation')),
        })
      }
    }
    catch (error) {
      notifyUnexpectedError(error)
    }
    finally {
      showStopConfirm.value = false
      busy.value = false
    }
  }

  async function submit(rows: FleetReauthAccount[]) {
    if (busy.value || !directoryActionsReady.value)
      return
    const requested = new Set(rows.map(account => account.id))
    const accountIds = filtered.value
      .filter(account => requested.has(account.id) && ready(account))
      .map(account => account.id)
    if (!accountIds.length)
      return
    const requestId = generateRequestId()
    cache.invalidate()
    busy.value = true
    batchId.value = requestId
    batchJobs.value = []
    if (['batch_success', 'batch_unfinished'].includes(authFilter.value)) {
      accountFilter.value = 'error'
      authFilter.value = 'all'
    }
    try {
      receiveState(await fleetReauthSubmit(accountIds, requestId))
      selected.value = selected.value.filter(id => !accountIds.includes(id))
      try {
        await fleetReauthTick({ silent: true })
      }
      catch (error) {
        tickWarning.value = t('fleetReauth.table.tickFailed', {
          message: errorMessage(error, t('fleetReauth.errors.operation')),
        })
      }
      receiveState(await fleetReauthJobs({ silent: true }))
    }
    catch (error) {
      notifyUnexpectedError(error)
      try {
        receiveState(await fleetReauthJobs({ silent: true }))
      }
      catch {}
    }
    finally {
      busy.value = false
    }
  }

  watch(active, (count) => {
    if (count && !polling)
      schedulePoll()
  })

  function schedulePoll(delay = active.value ? 2000 : STATUS_POLL_INTERVAL) {
    clearTimeout(timer)
    timer = undefined
    if (destroyed || pageHidden())
      return
    timer = setTimeout(poll, delay)
  }

  async function poll() {
    if (destroyed || polling || pageHidden())
      return
    polling = true
    try {
      if (Date.now() - lastExecutorRead >= STATUS_POLL_INTERVAL)
        void readExecutorStatus()
      if (!busy.value && !automationBusy.value && !concurrencyBusy.value) {
        if (active.value && !ticking && Date.now() - lastTick >= STATUS_POLL_INTERVAL) {
          lastTick = Date.now()
          ticking = true
          void fleetReauthTick({ silent: true })
            .then(() => {
              tickWarning.value = ''
            })
            .catch((error: unknown) => {
              if (!destroyed) {
                tickWarning.value = t('fleetReauth.table.tickFailed', {
                  message: errorMessage(error, t('fleetReauth.errors.operation')),
                })
              }
            })
            .finally(() => {
              ticking = false
            })
        }
        const ended = await readJobStatus(true)
        if (destroyed || busy.value)
          return
        const accountsDue = !loading.value && Date.now() - lastAccountsRead >= ACCOUNT_REFRESH_INTERVAL
        if (!ended && (accountsDue || retryDirectory))
          void readFullAccounts(true).catch(() => undefined)
      }
    }
    finally {
      polling = false
      schedulePoll()
    }
  }

  function onVisibilityChange() {
    if (destroyed)
      return
    if (pageHidden()) {
      clearTimeout(timer)
      timer = undefined
      return
    }
    clearTimeout(timer)
    timer = undefined
    void poll()
  }

  async function loadInitial() {
    loading.value = !cachedAccounts
    void readExecutorStatus()
    void readJobStatus(true).finally(() => schedulePoll())
    // 首次进入先显示异常账号，完整列表先返回时丢弃迟到的部分结果
    const preview = cachedAccounts
      ? undefined
      : fleetReauthAccountErrors({
          silent: true,
          signal: initialRequest.signal,
        }).then((result) => {
          if (!destroyed && !initialRequest.signal.aborted && !directoryComplete.value && result.accounts.length)
            applyAccounts(result)
        }).catch(() => undefined)
    try {
      await readFullAccounts(true)
    }
    catch {
      await preview
    }
    finally {
      loading.value = false
    }
  }

  async function load() {
    if (destroyed || busy.value || loading.value || directoryCompleting.value)
      return
    loading.value = true
    const status = readJobStatus(false)
    void readExecutorStatus()
    try {
      await readFullAccounts(false)
    }
    catch {}
    finally {
      loading.value = false
    }
    await status
  }

  onMounted(() => {
    if (hasDocument)
      document.addEventListener('visibilitychange', onVisibilityChange)
    void loadInitial()
  })

  onUnmounted(() => {
    importText.value = ''
    destroyed = true
    initialRequest.abort()
    directoryRequest?.abort()
    clearTimeout(timer)
    if (hasDocument)
      document.removeEventListener('visibilitychange', onVisibilityChange)
  })

  return {
    accounts,
    active,
    allIndeterminate,
    allSelected,
    accountEmptyText,
    accountFilter,
    accountSelection,
    accountStatusOptions,
    activeImportCount,
    authFilter,
    authPlaceholder,
    authSelection,
    authStatusOptions,
    authorizationView,
    automationBusy,
    automationEnabled,
    automationLoaded,
    batchProgressText,
    busy,
    cancel,
    canForce,
    canFreeFallback,
    chosen,
    clearSelection,
    closeDeleteConfirm,
    closeEnableConfirm,
    closeImport,
    concurrencyBusy,
    concurrencyOptions,
    concurrencySelection,
    confirmDeleteSelected,
    confirmEnableSelected,
    confirmFreeFallback,
    counters,
    deleting,
    directoryActionsReady,
    directoryCompleting,
    directoryPartialWarning,
    enableChosen,
    enableTargets,
    enabling,
    executorError,
    executorLoaded,
    executorStatus,
    filtered,
    forceSource,
    forceTarget,
    freeFallbackTarget,
    importEntries,
    importError,
    importsActive,
    importText,
    jobOf,
    jobs,
    lastUpdated,
    load,
    loading,
    openForce,
    openImport,
    page,
    pageIndeterminate,
    pageSelected,
    pageSize,
    plan,
    planOptions,
    ready,
    reauthChosen,
    redetectForce,
    refreshWarning,
    requestDeleteSelected,
    requestEnableSelected,
    requestFreeFallback,
    requestStopQueue,
    resultOf,
    search,
    selectAll,
    selectedIds,
    selectedRowKeys,
    selectOne,
    selectPage,
    setAutomation,
    setConcurrency,
    showDeleteConfirm,
    showEnableConfirm,
    showForce,
    showFreeFallback,
    showImport,
    showImportRecords,
    showResults,
    showStopConfirm,
    submit,
    submitForce,
    submitImport,
    visible,
  }
}
