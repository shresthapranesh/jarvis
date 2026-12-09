import {createFileRoute} from '@tanstack/react-router';

import {ApprovalsSection} from '../components/settings/ConfigSections';

export const Route = createFileRoute('/settings/approvals')({component: ApprovalsSection});
