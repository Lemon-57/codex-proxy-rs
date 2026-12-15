<script setup lang="ts">
import type { FleetReauthTeamAccount, FleetReauthTeamMember } from '@/api'
import { defineTableColumns, ZButton, ZConfirmDialog, ZDialog, ZSelect, ZTable, ZTag } from '@codex-proxy/ui'
import { computed, onMounted, ref } from 'vue'
import { useI18n } from 'vue-i18n'
import { fleetReauthRemoveTeamMember, fleetReauthTeamAccounts, fleetReauthTeamMembers } from '@/api'
import { errorMessage } from '@/utils/operation'

const emit = defineEmits<{ close: [] }>()

const { t } = useI18n({ useScope: 'global' })
const accounts = ref<FleetReauthTeamAccount[]>([])
const selected = ref('')
const members = ref<FleetReauthTeamMember[]>([])
const offset = ref(0)
const pageSize = ref(0)
const hasMore = ref(false)
const loadedFor = ref('')
const loadingAccounts = ref(false)
const loadingMembers = ref(false)
const removing = ref(false)
const pendingRemoval = ref<FleetReauthTeamMember | null>(null)
const showRemoveConfirm = ref(false)
const error = ref('')
const notice = ref('')

const open = computed({
  get: () => true,
  set: (value: boolean) => {
    if (!value && !removing.value)
      emit('close')
  },
})
const busy = computed(() => loadingAccounts.value || loadingMembers.value)
const options = computed(() => accounts.value
  .filter(account => account.enabled && !!account.workspaceId)
  .map(account => ({
    value: account.id,
    label: `${account.email || account.name || account.id} · ${account.workspaceId}`,
  })))
const selectedAccount = computed({
  get: () => selected.value,
  set: (accountId: string) => {
    selected.value = accountId || ''
    members.value = []
    offset.value = 0
    pageSize.value = 0
    hasMore.value = false
    loadedFor.value = ''
    error.value = ''
    notice.value = ''
  },
})
const columns = computed(() => defineTableColumns<FleetReauthTeamMember>([
  {
    key: 'email',
    label: t('fleetReauth.teamDirectory.columns.email'),
    kind: 'identity',
    minWidth: 220,
  },
  {
    key: 'name',
    label: t('fleetReauth.teamDirectory.columns.name'),
    kind: 'text',
    minWidth: 140,
  },
  {
    key: 'role',
    label: t('fleetReauth.teamDirectory.columns.role'),
    kind: 'text',
    width: 140,
  },
  {
    key: 'seatType',
    label: t('fleetReauth.teamDirectory.columns.seatType'),
    kind: 'text',
    width: 140,
  },
  {
    key: 'status',
    label: t('fleetReauth.teamDirectory.columns.status'),
    kind: 'status',
    width: 100,
  },
  {
    key: 'actions',
    label: t('fleetReauth.teamDirectory.columns.actions'),
    kind: 'actions',
    width: 96,
    hideable: false,
  },
]))

function memberLabel(member: FleetReauthTeamMember) {
  return member.email || member.name || member.id || '—'
}

function memberKey(member: FleetReauthTeamMember, index: number) {
  return member.id || member.email || `${offset.value}-${index}`
}

function protectedRole(role: string | null) {
  return (role || '').toLowerCase().split(/[-_ \t]/).some(part => part === 'owner' || part === 'admin')
}

async function loadAccounts() {
  loadingAccounts.value = true
  error.value = ''
  try {
    const result = await fleetReauthTeamAccounts({ silent: true })
    accounts.value = result.accounts
  }
  catch (cause) {
    error.value = t('fleetReauth.teamDirectory.readAccountsFailed', {
      message: errorMessage(cause, t('fleetReauth.errors.operation')),
    })
  }
  finally {
    loadingAccounts.value = false
  }
}

async function loadMembers(nextOffset: number) {
  const accountId = selected.value
  if (!accountId || nextOffset < 0 || loadingMembers.value)
    return
  loadingMembers.value = true
  error.value = ''
  notice.value = ''
  loadedFor.value = ''
  try {
    const result = await fleetReauthTeamMembers(accountId, nextOffset, { silent: true })
    members.value = result.members
    offset.value = nextOffset
    pageSize.value = result.pageSize
    hasMore.value = result.hasMore
    loadedFor.value = accountId
  }
  catch (cause) {
    error.value = t('fleetReauth.teamDirectory.readMembersFailed', {
      message: errorMessage(cause, t('fleetReauth.errors.operation')),
    })
  }
  finally {
    loadingMembers.value = false
  }
}

function requestRemove(member: FleetReauthTeamMember) {
  if (!member.id || removing.value)
    return
  error.value = ''
  notice.value = ''
  pendingRemoval.value = member
  showRemoveConfirm.value = true
}

async function confirmRemove() {
  const member = pendingRemoval.value
  if (!member?.id || !selected.value || removing.value)
    return
  showRemoveConfirm.value = false
  removing.value = true
  error.value = ''
  notice.value = ''
  try {
    await fleetReauthRemoveTeamMember(selected.value, member.id, { silent: true })
    pendingRemoval.value = null
    await loadMembers(offset.value)
    if (!error.value) {
      notice.value = t('fleetReauth.teamDirectory.removeSuccess', {
        member: memberLabel(member),
      })
    }
  }
  catch (cause) {
    error.value = t('fleetReauth.teamDirectory.removeFailed', {
      message: errorMessage(cause, t('fleetReauth.errors.operation')),
    })
  }
  finally {
    removing.value = false
  }
}

onMounted(loadAccounts)
</script>

<template>
  <ZDialog
    v-model="open"
    :title="t('fleetReauth.teamDirectory.title')"
    :description="t('fleetReauth.teamDirectory.description')"
    width="52rem"
    :show-close="!removing"
    :close-on-click-modal="!removing"
    :close-on-press-escape="!removing"
  >
    <div class="grid gap-3">
      <div class="flex flex-wrap items-center gap-2">
        <ZSelect
          v-model="selectedAccount"
          class="min-w-64 flex-1"
          :options="options"
          :disabled="busy || removing || !options.length"
          filterable
          :aria-label="t('fleetReauth.teamDirectory.accountAria')"
          :placeholder="t('fleetReauth.teamDirectory.accountPlaceholder')"
        />
        <ZButton
          :disabled="busy || removing || !selected"
          @click="loadMembers(0)"
        >
          {{ t('fleetReauth.teamDirectory.queryMembers') }}
        </ZButton>
      </div>

      <p v-if="notice" class="m-0 text-z-sm text-z-success" role="status">
        {{ notice }}
      </p>
      <p v-if="error" class="m-0 break-words text-z-sm text-z-error" role="alert">
        {{ error }}
      </p>
      <p v-else-if="busy" class="m-0 text-z-sm text-z-text-tertiary" role="status">
        {{ t('fleetReauth.teamDirectory.loading') }}
      </p>
      <p v-else-if="!options.length" class="m-0 text-z-sm text-z-text-tertiary">
        {{ t('fleetReauth.teamDirectory.noAccounts') }}
      </p>

      <template v-if="loadedFor && loadedFor === selected">
        <ZTable
          :columns="columns"
          :data="members"
          :row-key="memberKey"
          :loading="loadingMembers"
          :empty-text="t('fleetReauth.teamDirectory.noMembers')"
          size="small"
          show-header-when-empty
        >
          <template #email="{ row }">
            <span class="block truncate" :title="row.email || undefined">{{ row.email || '—' }}</span>
          </template>
          <template #name="{ row }">
            <span class="block truncate" :title="row.name || undefined">{{ row.name || '—' }}</span>
          </template>
          <template #role="{ row }">
            <span class="block truncate" :title="row.role || undefined">{{ row.role || '—' }}</span>
          </template>
          <template #seatType="{ row }">
            <span class="block truncate" :title="row.seatType || undefined">{{ row.seatType || '—' }}</span>
          </template>
          <template #status="{ row }">
            <ZTag :type="row.deactivated ? 'default' : 'success'" size="small">
              {{ row.deactivated ? t('fleetReauth.teamDirectory.deactivated') : t('fleetReauth.teamDirectory.active') }}
            </ZTag>
          </template>
          <template #actions="{ row }">
            <ZButton
              v-if="row.id && !row.deactivated && !protectedRole(row.role)"
              size="small"
              type="danger"
              :disabled="busy || removing"
              @click="requestRemove(row)"
            >
              {{ t('fleetReauth.teamDirectory.remove') }}
            </ZButton>
            <span v-else class="text-z-text-tertiary">—</span>
          </template>
        </ZTable>

        <div class="flex items-center justify-end gap-2">
          <ZButton
            size="small"
            :disabled="busy || removing || offset === 0"
            @click="loadMembers(offset - pageSize)"
          >
            {{ t('fleetReauth.teamDirectory.prevPage') }}
          </ZButton>
          <ZButton
            size="small"
            :disabled="busy || removing || !hasMore || pageSize <= 0"
            @click="loadMembers(offset + pageSize)"
          >
            {{ t('fleetReauth.teamDirectory.nextPage') }}
          </ZButton>
        </div>
      </template>
    </div>

    <template #footer>
      <ZButton :disabled="removing" @click="emit('close')">
        {{ t('fleetReauth.teamDirectory.close') }}
      </ZButton>
    </template>
  </ZDialog>

  <ZConfirmDialog
    v-model="showRemoveConfirm"
    :title="t('fleetReauth.teamDirectory.removeTitle')"
    destructive
    :confirm-text="t('fleetReauth.teamDirectory.removeConfirm')"
    :cancel-text="t('fleetReauth.teamDirectory.removeCancel')"
    :loading="removing"
    :confirm-disabled="!pendingRemoval?.id"
    @confirm="confirmRemove"
  >
    <p class="m-0 text-z-sm text-z-text-secondary">
      {{ t('fleetReauth.teamDirectory.removeDescription', { member: pendingRemoval ? memberLabel(pendingRemoval) : '' }) }}
    </p>
  </ZConfirmDialog>
</template>
