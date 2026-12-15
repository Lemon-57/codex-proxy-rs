<script setup lang="ts">
import type { FleetReauthImportEntry } from '../utils/import'
import type { FleetReauthJob } from '@/api'
import { ZButton, ZDialog, ZIconButton, ZScrollbar, ZTag } from '@codex-proxy/ui'
import { Square } from '@lucide/vue'
import { computed, ref } from 'vue'
import { useI18n } from 'vue-i18n'
import { isActive } from '../utils/format'

const props = defineProps<{
  active: boolean
  busy: boolean
  entries: FleetReauthImportEntry[]
}>()

const emit = defineEmits<{
  cancel: [job: FleetReauthJob]
}>()

const open = defineModel<boolean>({ required: true })

const { t } = useI18n({ useScope: 'global' })
const filter = ref<'all' | 'success' | 'failed'>('all')
const filters = computed(() => [
  {
    value: 'all' as const,
    label: t('fleetReauth.imports.filterAll'),
    count: props.entries.length,
  },
  {
    value: 'success' as const,
    label: t('fleetReauth.imports.filterSuccess'),
    count: props.entries.filter(entry => entry.job.status === 'success').length,
  },
  {
    value: 'failed' as const,
    label: t('fleetReauth.imports.filterFailed'),
    count: props.entries.filter(entry => ['failed', 'review', 'interrupted'].includes(entry.job.status)).length,
  },
])
const shownEntries = computed(() => {
  if (filter.value === 'success')
    return props.entries.filter(entry => entry.job.status === 'success')
  if (filter.value === 'failed')
    return props.entries.filter(entry => ['failed', 'review', 'interrupted'].includes(entry.job.status))
  return props.entries
})

function toneTag(tone: FleetReauthImportEntry['view']['tone']) {
  if (tone === 'danger')
    return 'danger'
  if (tone === 'success')
    return 'success'
  return 'default'
}
</script>

<template>
  <ZDialog v-model="open" :title="t('fleetReauth.imports.title')" width="48rem">
    <div class="flex flex-wrap items-center justify-between gap-2">
      <span v-if="active" class="text-z-xs text-z-link">{{ t('fleetReauth.imports.active') }}</span>
      <div
        class="ml-auto flex flex-wrap items-center gap-1"
        role="group"
        :aria-label="t('fleetReauth.imports.filterAria')"
      >
        <ZButton
          v-for="option in filters"
          :key="option.value"
          size="small"
          variant="plain"
          :type="filter === option.value ? 'primary' : 'default'"
          :aria-pressed="filter === option.value"
          @click="filter = option.value"
        >
          {{ option.label }} {{ option.count }}
        </ZButton>
      </div>
    </div>

    <ZScrollbar max-height="min(60dvh, 36rem)" class="mt-3">
      <ol v-if="shownEntries.length" class="m-0 grid list-none gap-2 p-0">
        <li
          v-for="entry in shownEntries"
          :key="entry.job.requestId"
          class="grid gap-1 rounded-z-sm border border-z-border bg-z-bg-container p-2.5"
        >
          <div class="flex min-w-0 flex-wrap items-center gap-2">
            <span class="min-w-0 flex-1 truncate font-emphasis text-z-text">
              {{
                t('fleetReauth.imports.line', {
                  line: entry.job.importInfo?.line ?? 0,
                  email: entry.job.importInfo?.email || '',
                })
              }}
            </span>
            <ZTag :type="toneTag(entry.view.tone)" size="small">
              {{ entry.view.label }}
            </ZTag>
            <ZIconButton
              v-if="isActive(entry.job)"
              size="small"
              :disabled="busy"
              :title="t('fleetReauth.imports.cancelLineTitle')"
              :aria-label="t('fleetReauth.imports.cancelLineAria', { line: entry.job.importInfo?.line ?? 0 })"
              @click="emit('cancel', entry.job)"
            >
              <Square class="size-3.5" />
            </ZIconButton>
          </div>

          <p v-if="entry.view.issue" class="m-0 break-words text-z-xs text-z-error">
            <strong>{{ t('fleetReauth.imports.failureReason') }}</strong>
            {{ entry.view.issue }}
          </p>
          <p class="m-0 break-words text-z-xs text-z-text-secondary">
            {{ entry.view.current }}
          </p>
          <p v-if="entry.view.action" class="m-0 text-z-xs text-z-text-tertiary">
            {{ entry.view.action }}
          </p>
          <p v-if="entry.view.note" class="m-0 text-z-xs text-z-text-tertiary">
            {{ entry.view.note }}
          </p>

          <details class="text-z-xs text-z-text-tertiary">
            <summary class="cursor-pointer select-none">
              {{ t('fleetReauth.imports.historySummary') }}
            </summary>
            <p class="m-0 mt-1 break-words">
              {{ t('fleetReauth.imports.originalPrefix') }}{{ entry.view.original }}
            </p>
            <p v-if="entry.view.followup" class="m-0 mt-1 break-words">
              {{ t('fleetReauth.imports.followupPrefix') }}{{ entry.view.followup }}
            </p>
          </details>
        </li>
      </ol>
      <p v-else class="m-0 py-3 text-center text-z-sm text-z-text-tertiary">
        {{
          filter === 'failed'
            ? t('fleetReauth.imports.emptyFailed')
            : t('fleetReauth.imports.emptySuccess')
        }}
      </p>
    </ZScrollbar>

    <template #footer>
      <ZButton @click="open = false">
        {{ t('common.actions.close') }}
      </ZButton>
    </template>
  </ZDialog>
</template>
