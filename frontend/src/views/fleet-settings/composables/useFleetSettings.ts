import type { ReauthSettingsForm } from '../types'
import type {
  FleetSettingsActivation,
  FleetSettingsGateway,
  FleetSettingsGatewayGroupsResult,
  FleetSettingsGatewayMigrateResult,
  FleetSettingsGatewayRole,
  FleetSettingsGatewaySchedule,
  FleetSettingsHistoryItem,
  FleetSettingsReauthConfig,
  FleetSettingsStatus,
  FleetSettingsTeamJob,
  FleetSettingsTeamSettings,
  FleetSettingsTeamState,
} from '@/api'
import { cloneDeep, isEqual } from 'es-toolkit'
import { computed, onBeforeUnmount, reactive, shallowRef } from 'vue'
import {
  fleetSettingsCancelTeamJob,
  fleetSettingsMigrateLegacy,
  fleetSettingsSaveActivation,
  fleetSettingsSaveReauthConfig,
  fleetSettingsUpdateGateway,
  fleetSettingsUpdateTeam,
  getFleetSettingsActivation,
  getFleetSettingsGatewayGroups,
  getFleetSettingsHistory,
  getFleetSettingsReauthConfig,
  getFleetSettingsState,
  getFleetSettingsStatus,
  getFleetSettingsTeamJob,
  getFleetSettingsTeamJobs,
} from '@/api'
import { useAsyncAction } from '@/composables/useAsyncAction'
import { t } from '@/i18n'
import { notification as ZNotification } from '@/plugins/notification'
import { errorMessage } from '@/utils/operation'
import {
  defaultGatewaySettings,
  defaultReauthForm,
  defaultTeamSettings,
} from '../constants'
import { emailsToText, textToEmails } from '../utils/format'

const GATEWAY_ROLES: FleetSettingsGatewayRole[] = ['pool', 'member', 'mother']
const GATEWAY_GROUP_KEYS = {
  pool: 'poolGroupId',
  member: 'memberGroupId',
  mother: 'motherGroupId',
} as const
const MIGRATE_POLL_INTERVAL_MS = 2500
const MIGRATE_MAX_POLL_MS = 12 * 60 * 60 * 1000

function boundedNumber(
  value: unknown,
  fallback: number,
  minimum: number,
  maximum?: number,
) {
  if (value === null || value === undefined || value === '')
    return fallback
  const numeric = Number(value)
  if (!Number.isFinite(numeric))
    return fallback
  const floored = Math.floor(numeric)
  const clamped = Math.max(minimum, floored)
  if (maximum === undefined)
    return clamped
  return Math.min(maximum, clamped)
}

function booleanValue(value: unknown, fallback: boolean) {
  if (typeof value === 'boolean')
    return value
  return fallback
}

function groupIdValue(value: unknown) {
  const text = typeof value === 'string'
    ? value.trim()
    : ''
  return text || null
}

function normalizeTeamSettings(input?: Partial<FleetSettingsTeamSettings>): FleetSettingsTeamSettings {
  const fallback = defaultTeamSettings()
  const kickWindow = ['5h', '7d', 'time'].includes(String(input?.kickWindow || ''))
    ? input?.kickWindow as FleetSettingsTeamSettings['kickWindow']
    : fallback.kickWindow
  return {
    autoRefill: booleanValue(input?.autoRefill, fallback.autoRefill),
    threshold: boundedNumber(input?.threshold, fallback.threshold, 1, 100),
    checkInterval: boundedNumber(input?.checkInterval, fallback.checkInterval, 30),
    kickOnExhausted: booleanValue(input?.kickOnExhausted, fallback.kickOnExhausted),
    kickWindow,
    kickAfterHours: boundedNumber(input?.kickAfterHours, fallback.kickAfterHours, 1, 720),
    promoteJoinedAccounts: booleanValue(input?.promoteJoinedAccounts, fallback.promoteJoinedAccounts),
    concurrency: boundedNumber(input?.concurrency, fallback.concurrency, 1, 10),
  }
}

function normalizeGatewaySchedule(
  input?: Partial<FleetSettingsGatewaySchedule>,
): FleetSettingsGatewaySchedule {
  return {
    concurrencyLimit: boundedNumber(input?.concurrencyLimit, 5, 1, 100),
    weight: boundedNumber(input?.weight, 1, 1, 100),
  }
}

function normalizeGateway(input?: Partial<FleetSettingsGateway>): FleetSettingsGateway {
  const fallback = defaultGatewaySettings()
  return {
    poolGroupId: groupIdValue(input?.poolGroupId),
    memberGroupId: groupIdValue(input?.memberGroupId),
    motherGroupId: groupIdValue(input?.motherGroupId),
    member: normalizeGatewaySchedule(input?.member ?? fallback.member),
    mother: normalizeGatewaySchedule(input?.mother ?? fallback.mother),
  }
}

export function useFleetSettings() {
  const teamLoading = shallowRef(false)
  const teamError = shallowRef('')
  const configLoading = shallowRef(false)
  const configError = shallowRef('')
  const statusLoading = shallowRef(false)
  const statusError = shallowRef('')
  const activationLoading = shallowRef(false)
  const activationError = shallowRef('')
  const historyLoading = shallowRef(false)
  const historyError = shallowRef('')
  const gatewayGroupsLoading = shallowRef(false)
  const gatewayGroupsError = shallowRef('')
  const gatewayError = shallowRef('')
  const teamState = shallowRef<FleetSettingsTeamState | null>(null)
  const gatewayGroups = shallowRef<FleetSettingsGatewayGroupsResult | null>(null)
  const gatewayGroupsLoaded = shallowRef(false)
  const reauthConfig = shallowRef<FleetSettingsReauthConfig | null>(null)
  const runtimeStatus = shallowRef<FleetSettingsStatus | null>(null)
  const activation = shallowRef<FleetSettingsActivation | null>(null)
  const history = shallowRef<FleetSettingsHistoryItem[]>([])
  const historyTotal = shallowRef(0)
  const historyPage = shallowRef(1)
  const historyPageSize = shallowRef(20)
  const migrateJob = shallowRef<FleetSettingsTeamJob<FleetSettingsGatewayMigrateResult> | null>(null)
  const migrateError = shallowRef('')
  let disposed = false

  const teamForm = reactive<FleetSettingsTeamSettings>(defaultTeamSettings())
  const gatewayForm = reactive<FleetSettingsGateway>(defaultGatewaySettings())
  const reauthForm = reactive<ReauthSettingsForm>(defaultReauthForm())
  const savedTeam = shallowRef<FleetSettingsTeamSettings>(defaultTeamSettings())
  const savedGateway = shallowRef<FleetSettingsGateway>(defaultGatewaySettings())
  const savedReauth = shallowRef({
    poolUrl: '',
    mailshopRtEmails: [] as string[],
    concurrency: 6,
  })

  const saveTeamAction = useAsyncAction()
  const saveGatewayAction = useAsyncAction()
  const saveReauthAction = useAsyncAction()
  const saveActivationAction = useAsyncAction()
  const gatewayGroupsAction = useAsyncAction()
  const migrateStartAction = useAsyncAction()
  const migrateCancelAction = useAsyncAction()

  const teamDirty = computed(() => !isEqual(teamForm, savedTeam.value))
  const gatewayDirty = computed(() => !isEqual(gatewayForm, savedGateway.value))
  const reauthDirty = computed(() => (
    !isEqual(
      {
        poolUrl: reauthForm.poolUrl.trim(),
        mailshopRtEmails: textToEmails(reauthForm.mailshopRtEmailsText),
        concurrency: reauthForm.concurrency,
      },
      savedReauth.value,
    )
    || Boolean(
      reauthForm.poolToken.trim()
      || reauthForm.mailshopRtApiKey.trim()
      || reauthForm.mailcomKey.trim(),
    )
  ))
  const initialLoading = computed(() => (
    teamLoading.value
    || configLoading.value
    || statusLoading.value
    || activationLoading.value
    || historyLoading.value
  ))
  const gatewayState = computed(() => teamState.value?.gateway ?? null)

  function effectiveGatewayGroupId(role: FleetSettingsGatewayRole) {
    const explicit = gatewayForm[GATEWAY_GROUP_KEYS[role]]
    if (explicit)
      return explicit
    return gatewayGroups.value?.resolved[role]?.id || ''
  }

  const gatewayGroupConflict = computed(() => {
    const ids = GATEWAY_ROLES
      .map(role => effectiveGatewayGroupId(role))
      .filter(Boolean)
    return new Set(ids).size !== ids.length
  })

  function applyTeamSettings(settings?: Partial<FleetSettingsTeamSettings>) {
    Object.assign(teamForm, normalizeTeamSettings(settings))
    savedTeam.value = cloneDeep(teamForm)
  }

  function applyGatewaySettings(settings?: Partial<FleetSettingsGateway>) {
    Object.assign(gatewayForm, normalizeGateway(settings))
    savedGateway.value = cloneDeep(gatewayForm)
  }

  function applyReauthConfig(config: FleetSettingsReauthConfig) {
    reauthConfig.value = config
    reauthForm.poolUrl = config.poolUrl || ''
    reauthForm.poolToken = ''
    reauthForm.mailshopRtApiKey = ''
    reauthForm.mailcomKey = ''
    reauthForm.mailshopRtEmailsText = emailsToText(config.mailshopRtEmails)
    reauthForm.concurrency = boundedNumber(config.concurrency, 6, 1, 16)
    savedReauth.value = {
      poolUrl: reauthForm.poolUrl.trim(),
      mailshopRtEmails: textToEmails(reauthForm.mailshopRtEmailsText),
      concurrency: reauthForm.concurrency,
    }
  }

  async function loadTeamState(silent = false) {
    if (teamLoading.value)
      return
    teamLoading.value = true
    teamError.value = ''
    try {
      const data = await getFleetSettingsState({ silent })
      teamState.value = data
      applyTeamSettings(data.settings)
      applyGatewaySettings(data.settings.gateway)
    }
    catch (cause) {
      teamError.value = errorMessage(cause)
    }
    finally {
      teamLoading.value = false
    }
  }

  async function refreshGatewayState() {
    try {
      teamState.value = await getFleetSettingsState({ silent: true })
    }
    catch (cause) {
      gatewayError.value = errorMessage(cause)
    }
  }

  async function loadReauthConfig(silent = false) {
    if (configLoading.value)
      return
    configLoading.value = true
    configError.value = ''
    try {
      applyReauthConfig(await getFleetSettingsReauthConfig({ silent }))
    }
    catch (cause) {
      configError.value = errorMessage(cause)
    }
    finally {
      configLoading.value = false
    }
  }

  async function loadStatus(silent = false) {
    if (statusLoading.value)
      return
    statusLoading.value = true
    statusError.value = ''
    try {
      runtimeStatus.value = await getFleetSettingsStatus({ silent })
    }
    catch (cause) {
      statusError.value = errorMessage(cause)
    }
    finally {
      statusLoading.value = false
    }
  }

  async function loadActivation(silent = false) {
    if (activationLoading.value)
      return
    activationLoading.value = true
    activationError.value = ''
    try {
      activation.value = await getFleetSettingsActivation({ silent })
    }
    catch (cause) {
      activationError.value = errorMessage(cause)
    }
    finally {
      activationLoading.value = false
    }
  }

  let historySequence = 0

  async function loadHistory(silent = false) {
    const sequence = ++historySequence
    historyLoading.value = true
    historyError.value = ''
    try {
      const result = await getFleetSettingsHistory(
        { page: historyPage.value, pageSize: historyPageSize.value },
        { silent },
      )
      if (sequence !== historySequence)
        return
      if (Array.isArray(result)) {
        history.value = result
        historyTotal.value = result.length
        historyPage.value = 1
      }
      else {
        history.value = result.items
        historyTotal.value = result.total
        historyPage.value = result.page
        historyPageSize.value = result.pageSize
      }
    }
    catch (cause) {
      if (sequence === historySequence)
        historyError.value = errorMessage(cause)
    }
    finally {
      if (sequence === historySequence)
        historyLoading.value = false
    }
  }

  async function changeHistoryPage(page: number) {
    historyPage.value = page
    await loadHistory()
  }

  async function changeHistoryPageSize(pageSize: number) {
    historyPageSize.value = pageSize
    historyPage.value = 1
    await loadHistory()
  }

  async function loadGatewayGroups(silent = false) {
    await gatewayGroupsAction.run(async () => {
      gatewayGroupsLoading.value = true
      gatewayGroupsError.value = ''
      try {
        gatewayGroups.value = await getFleetSettingsGatewayGroups({ silent })
        gatewayGroupsLoaded.value = true
      }
      catch (cause) {
        gatewayGroupsError.value = errorMessage(cause)
      }
      finally {
        gatewayGroupsLoading.value = false
      }
    })
  }

  async function saveTeamSettings() {
    teamError.value = ''
    return (await saveTeamAction.run(
      async () => {
        const result = await fleetSettingsUpdateTeam(normalizeTeamSettings(teamForm))
        teamState.value = result.state
        applyTeamSettings(result.settings)
        ZNotification.success({
          message: t('fleetSettings.team.saved'),
        })
        await loadHistory(true)
        return true
      },
      {
        onError: (cause) => {
          teamError.value = errorMessage(cause)
        },
      },
    )) === true
  }

  async function saveGatewaySettings() {
    gatewayError.value = ''
    if (gatewayGroupConflict.value) {
      gatewayError.value = t('fleetSettings.gateway.groupConflict')
      return false
    }
    return (await saveGatewayAction.run(
      async () => {
        const result = await fleetSettingsUpdateGateway(normalizeGateway(gatewayForm))
        teamState.value = result.state
        applyGatewaySettings(result.settings.gateway)
        ZNotification.success({
          message: t('fleetSettings.gateway.saved'),
        })
        await Promise.allSettled([
          loadHistory(true),
          loadGatewayGroups(true),
        ])
        return true
      },
      {
        onError: (cause) => {
          gatewayError.value = errorMessage(cause)
        },
      },
    )) === true
  }

  let migrateTimer: ReturnType<typeof setInterval> | undefined
  let migrateDeadline = 0
  let migratePolling = false
  let migrateTimerJobId = ''

  function stopMigratePolling() {
    migrateTimerJobId = ''
    if (!migrateTimer)
      return
    clearInterval(migrateTimer)
    migrateTimer = undefined
  }

  function startMigratePolling(jobId: string) {
    if (disposed)
      return
    if (migrateTimer && migrateTimerJobId === jobId)
      return
    stopMigratePolling()
    migrateTimerJobId = jobId
    migrateDeadline = Date.now() + MIGRATE_MAX_POLL_MS
    migrateTimer = setInterval(() => {
      void pollMigrateJob(jobId)
    }, MIGRATE_POLL_INTERVAL_MS)
  }

  async function pollMigrateJob(jobId: string) {
    if (migratePolling || disposed)
      return
    if (Date.now() > migrateDeadline) {
      stopMigratePolling()
      migrateError.value = t('fleetSettings.gateway.migrateTimeout')
      return
    }
    migratePolling = true
    try {
      const job = await getFleetSettingsTeamJob<FleetSettingsGatewayMigrateResult>(
        jobId,
        { silent: true },
      )
      if (disposed || migrateJob.value?.id !== jobId)
        return
      migrateJob.value = job
      if (job.status === 'done' || job.status === 'failed') {
        stopMigratePolling()
        await refreshGatewayState()
        void loadGatewayGroups(true)
      }
    }
    catch (cause) {
      migrateError.value = errorMessage(cause)
    }
    finally {
      migratePolling = false
    }
  }

  async function loadMigrateJob(silent = false) {
    try {
      const response = await getFleetSettingsTeamJobs<FleetSettingsGatewayMigrateResult>({ silent })
      if (disposed)
        return
      const jobs = Array.isArray(response.jobs)
        ? response.jobs
        : []
      const migrateJobs = jobs.filter(job => job.kind === 'gateway-migrate')
      const activeJob = migrateJobs.find(job => job.status === 'running')
        || migrateJobs.find(job => job.status === 'queued')
      if (activeJob) {
        migrateError.value = ''
        migrateJob.value = activeJob
        startMigratePolling(activeJob.id)
        return
      }
      const localJob = migrateJob.value
      if (localJob && (localJob.status === 'queued' || localJob.status === 'running')) {
        if (!migrateTimer)
          startMigratePolling(localJob.id)
        return
      }
      if (migrateJobs.length > 0) {
        migrateError.value = ''
        migrateJob.value = migrateJobs[0]
        stopMigratePolling()
        return
      }
      migrateError.value = ''
      migrateJob.value = null
      stopMigratePolling()
    }
    catch (cause) {
      if (!silent)
        migrateError.value = errorMessage(cause)
    }
  }

  async function startLegacyMigration() {
    migrateError.value = ''
    return (await migrateStartAction.run(
      async () => {
        const response = await fleetSettingsMigrateLegacy()
        migrateJob.value = response.job
        startMigratePolling(response.job.id)
        ZNotification.success({
          message: t('fleetSettings.gateway.migrateStarted'),
        })
        return true
      },
      {
        onError: (cause) => {
          migrateError.value = errorMessage(cause)
        },
      },
    )) === true
  }

  async function cancelLegacyMigration() {
    const job = migrateJob.value
    if (!job)
      return
    migrateError.value = ''
    await migrateCancelAction.run(
      async () => {
        migrateJob.value = await fleetSettingsCancelTeamJob<FleetSettingsGatewayMigrateResult>(job.id)
      },
      {
        onError: (cause) => {
          migrateError.value = errorMessage(cause)
        },
      },
    )
  }

  onBeforeUnmount(() => {
    disposed = true
    stopMigratePolling()
  })

  async function saveReauthSettings() {
    configError.value = ''
    return (await saveReauthAction.run(
      async () => {
        const config = await fleetSettingsSaveReauthConfig({
          poolUrl: reauthForm.poolUrl.trim(),
          poolToken: reauthForm.poolToken.trim() || undefined,
          mailshopRtApiKey: reauthForm.mailshopRtApiKey.trim() || undefined,
          mailcomKey: reauthForm.mailcomKey.trim() || undefined,
          mailshopRtEmails: textToEmails(reauthForm.mailshopRtEmailsText),
          concurrency: boundedNumber(reauthForm.concurrency, 6, 1, 16),
        })
        applyReauthConfig(config)
        ZNotification.success({
          message: t('fleetSettings.reauth.saved'),
        })
        await loadHistory(true)
        return true
      },
      {
        onError: (cause) => {
          configError.value = errorMessage(cause)
        },
      },
    )) === true
  }

  async function saveActivation(next: FleetSettingsActivation) {
    activationError.value = ''
    return (await saveActivationAction.run(
      async () => {
        const result = await fleetSettingsSaveActivation(next)
        activation.value = result
        if (runtimeStatus.value) {
          runtimeStatus.value = {
            ...runtimeStatus.value,
            reauthActive: result.reauth,
            teamActive: result.team,
          }
        }
        ZNotification.success({
          message: t('fleetSettings.activation.saved'),
        })
        await loadHistory(true)
        return true
      },
      {
        onError: (cause) => {
          activationError.value = errorMessage(cause)
        },
      },
    )) === true
  }

  async function loadAll(silent = false) {
    await Promise.allSettled([
      loadTeamState(silent),
      loadReauthConfig(silent),
      loadStatus(silent),
      loadActivation(silent),
      loadHistory(silent),
      loadMigrateJob(silent),
    ])
  }

  return {
    teamLoading,
    teamError,
    configLoading,
    configError,
    statusLoading,
    statusError,
    activationLoading,
    activationError,
    historyLoading,
    historyError,
    gatewayGroupsLoading,
    gatewayGroupsError,
    gatewayError,
    teamState,
    gatewayState,
    gatewayGroups,
    gatewayGroupsLoaded,
    gatewayGroupConflict,
    reauthConfig,
    runtimeStatus,
    activation,
    history,
    historyTotal,
    historyPage,
    historyPageSize,
    teamForm,
    gatewayForm,
    reauthForm,
    teamDirty,
    gatewayDirty,
    reauthDirty,
    initialLoading,
    savingTeam: saveTeamAction.loading,
    savingGateway: saveGatewayAction.loading,
    savingReauth: saveReauthAction.loading,
    savingActivation: saveActivationAction.loading,
    loadingGatewayGroups: gatewayGroupsAction.loading,
    migrateJob,
    migrateStarting: migrateStartAction.loading,
    migrateCancelling: migrateCancelAction.loading,
    migrateError,
    loadAll,
    loadTeamState,
    loadReauthConfig,
    loadStatus,
    loadActivation,
    loadHistory,
    changeHistoryPage,
    changeHistoryPageSize,
    loadGatewayGroups,
    loadMigrateJob,
    saveTeamSettings,
    saveGatewaySettings,
    startLegacyMigration,
    cancelLegacyMigration,
    saveReauthSettings,
    saveActivation,
  }
}
