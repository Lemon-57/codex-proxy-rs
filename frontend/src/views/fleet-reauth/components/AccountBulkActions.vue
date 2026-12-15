<script setup lang="ts">
import { ZButton, ZCheckbox, ZIconButton } from '@codex-proxy/ui'
import { KeyRound, Power, Square, Trash2, X } from '@lucide/vue'
import { useI18n } from 'vue-i18n'

defineProps<{
  activeQueue: number
  allIndeterminate: boolean
  allSelected: boolean
  busy: boolean
  deleting: boolean
  directoryActionsReady: boolean
  enableCount: number
  enabling: boolean
  filteredCount: number
  reauthCount: number
  selectedCount: number
}>()

const emit = defineEmits<{
  clear: []
  delete: []
  enable: []
  reauth: []
  stopQueue: []
  toggleAll: [checked: boolean]
}>()

const { t } = useI18n({ useScope: 'global' })
</script>

<template>
  <div
    class="flex min-w-0 flex-wrap items-center justify-end gap-2"
    role="group"
    :aria-label="t('fleetReauth.bulk.groupAria')"
  >
    <ZButton
      v-if="activeQueue > 0"
      size="small"
      :disabled="busy"
      @click="emit('stopQueue')"
    >
      <template #icon>
        <Square class="size-3.5" />
      </template>
      {{ t('fleetReauth.bulk.stopQueue') }}
    </ZButton>

    <div class="flex min-w-0 items-center gap-2">
      <ZCheckbox
        :model-value="allSelected"
        :indeterminate="allIndeterminate"
        :disabled="!filteredCount || busy || !directoryActionsReady"
        :label="t('fleetReauth.selection.selectAllFiltered')"
        :title="t('fleetReauth.selection.selectAllFilteredTitle')"
        @update:model-value="emit('toggleAll', $event)"
      />
      <span class="text-z-sm text-z-text-secondary">
        {{ t('fleetReauth.selection.selectedCount', { selected: selectedCount, total: filteredCount }) }}
      </span>
      <ZIconButton
        v-if="selectedCount > 0"
        size="small"
        variant="plain"
        :disabled="busy"
        :title="t('fleetReauth.selection.clear')"
        :aria-label="t('fleetReauth.selection.clearAria')"
        @click="emit('clear')"
      >
        <X class="size-3.5" />
      </ZIconButton>
    </div>

    <template v-if="selectedCount > 0">
      <ZButton
        size="small"
        type="success"
        :loading="enabling"
        :disabled="busy || !directoryActionsReady || enableCount === 0"
        :title="t('fleetReauth.bulk.enableTitle')"
        @click="emit('enable')"
      >
        <template #icon>
          <Power class="size-3.5" />
        </template>
        {{
          enableCount > 0
            ? t('fleetReauth.bulk.enableSelectedCount', { count: enableCount })
            : t('fleetReauth.bulk.enableSelected')
        }}
      </ZButton>
      <ZButton
        size="small"
        type="danger"
        :loading="deleting"
        :disabled="busy || !directoryActionsReady"
        :title="t('fleetReauth.bulk.deleteTitle')"
        @click="emit('delete')"
      >
        <template #icon>
          <Trash2 class="size-3.5" />
        </template>
        {{ t('fleetReauth.bulk.deleteSelectedCount', { count: selectedCount }) }}
      </ZButton>
      <ZButton
        size="small"
        type="primary"
        :disabled="busy || !directoryActionsReady || reauthCount === 0"
        :title="t('fleetReauth.bulk.reauthorizeTitle')"
        @click="emit('reauth')"
      >
        <template #icon>
          <KeyRound class="size-4" />
        </template>
        {{
          reauthCount > 0
            ? t('fleetReauth.bulk.reauthorizeSelectedCount', { count: reauthCount })
            : t('fleetReauth.bulk.reauthorizeSelected')
        }}
      </ZButton>
    </template>
  </div>
</template>
