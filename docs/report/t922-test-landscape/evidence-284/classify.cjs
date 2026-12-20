// First match is the primary tested contract. `hits` preserves other rule matches.
// Tokens (not substrings: drive != driver). Generic storage/auth are fallback.
const rules = [
 ['External grant', /(?:^|_)external_(?:workdir_)?grant(?:_|$)|^grant_cleanup(?:_|$)|^external_workdir_cleanup(?:_|$)/],
 ['Journal', /(?:^|_)journal(?:_|$)/],
 ['Drive', /(?:^|_)drive(?:_|$)/],
 ['Memory', /(?:^|_)memory(?:_|$)/],
 ['Subject Body', /(?:^|_)subject_body(?:_|$)/],
 ['Job', /(?:^|_)(?:job|jobs)(?:_|$)/],
 ['Plugin/Service', /^(?:plugin_|service_(?:connection|contract|queue|runtime|lifecycle|delegation)|feature_initialization)/],
 ['MR/Review', /(?:^|_)(?:mr|merge_request|publication|review)(?:_|$)/],
 ['Ticket/Assignment', /(?:^|_)(?:ticket|assignment|orchestrator)(?:_|$)|^assign_(?:worker|ticket)/],
 ['Chat/Messaging', /(?:^|_)(?:chat|messaging|notification|notice|inbox)(?:_|$)/],
 ['Workdir/Repository', /(?:^|_)(?:workdir|workdirs|working_directory|repository|git)(?:_|$)/],
 ['Subject lifecycle', /(?:^|_)(?:subject_deletion|subject_spawn|subject_registration|subject_restore|subject_removal)(?:_|$)|^retention$/],
 ['Worker/Runtime/Session', /(?:^|_)(?:worker|runtime|session|controller|protocol|worker_runtime)(?:_|$)/],
 ['Config/Profile', /(?:^|_)(?:config|configuration|profile|profiles|settings|adoption)(?:_|$)/],
 ['Auth/Admission', /(?:^|_)(?:auth|authorization|authority|permissions?|policy|admission|membership|role|scope|passkey|login|whoami|grant)(?:_|$)/],
 ['Store/Infrastructure', /^(?:store|db_execution_tests|hosts|observation|observations|logger|audit|api_logging_tests|startup_result_tests|schema|storage_owner_tests)$/],
];
function classify(name) {
 const parts=name.split('::');
 const segments=parts.filter(s=>s!=='tests' && s!=='server' && s!=='store');
 const hits=rules.filter(([,rule])=>segments.some(s=>rule.test(s))).map(([k])=>k);
 // Nearest domain-specific modules and high-time mixed contracts audited separately.
 // The broad token `job` alone does not transfer a subject-deletion contract to Job.
 const fix=[
  ['Memory', /::subjektiv_memory_journal_tests::/],
  ['複合境界', /::drive_and_config_preflight_keep_live_authority_owned_and_report_overload_as_availability$/],
  ['External grant', /::(?:expired_external_provider_recovers_same_cleanup_after_durable_release|external_provider_websocket_runs_production_cli_pump_for_images_and_revoke)$/],
  ['Config/Profile', /^(?:config_adoption|config_source)::|::(?:configuration_adoption_http_integration|workspace_config_integration|value_profiles_tests)::/],
  ['Worker/Runtime/Session', /::guarded_spawn_preserves_capabilities_independent_of_creation_selector$/],
  ['Auth/Admission', /::workspace_server_router_requires_identity_for_scoped_rest$/],
  ['Subject lifecycle', /::subject_deletion_tests::/],
  ['Plugin/Service', /::plugin_host_tests::.*::service_connection::|::plugin_controller_tests::/],
  ['MR/Review', /::ordinary_subject_mr::/],
  ['Ticket/Assignment', /::assignment_(?:start|delivery|tracking)_tests::/],
  ['Chat/Messaging', /::chat_tests::|::chat_delegation_connected::/],
 ];
 const override=fix.find(([,rule])=>rule.test(name))?.[0];
 const primary=override??hits[0]??(parts[0]==='store'?'Store/Infrastructure':'未分類');
 return {primary, hits, rule:override?'module override':hits.length?'token precedence':primary==='未分類'?'unclassified':'store fallback'};
}
module.exports={classify};
