import type { FleetReauthAccount, FleetTeamState } from '@/api'
import { defineStore } from 'pinia'
import { watch } from 'vue'
import { useAuthStore } from './auth'

// 仅在当前登录会话内复用完整列表，页面重新挂载后仍会后台核对
export const useFleetPages = defineStore('fleet-pages', () => {
  const auth = useAuthStore()
  const lifetime = 60_000
  let accounts: FleetReauthAccount[] | undefined
  let overview: FleetTeamState | undefined
  let accountsAt = 0
  let overviewAt = 0
  let revision = 0

  function invalidate() {
    revision += 1
    accounts = undefined
    overview = undefined
  }

  watch(() => auth.sessionGeneration, invalidate, { flush: 'sync' })

  function saveAccounts(rows: FleetReauthAccount[], requestRevision: number) {
    if (revision === requestRevision) {
      accounts = rows
      accountsAt = Date.now()
    }
  }

  function saveOverview(state: FleetTeamState, requestRevision: number) {
    if (revision !== requestRevision)
      return
    overview = {
      ...state,
      children: [],
      teams: state.teams.map(team => ({ ...team, currentAccounts: undefined })),
    }
    overviewAt = Date.now()
  }

  return {
    invalidate,
    saveAccounts,
    saveOverview,
    revision: () => revision,
    accounts: () => Date.now() - accountsAt < lifetime
      ? accounts
      : undefined,
    overview: () => Date.now() - overviewAt < lifetime
      ? overview
      : undefined,
  }
})
