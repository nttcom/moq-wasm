# [XS] Cache the builds that the console and SIP gateway E2E jobs run

Next: in `.github/workflows/e2e.yml:460`, build `-p console -p relay -p recorder -p bot-dispatcher` (`tests/browser-e2e/run-console-e2e.mjs`) and add `-p relay -p vts -p sip-gateway -p sip-gateway-e2e` (`tests/sip-gateway-e2e/run.sh`).

## Goal

`console_e2e` and `sip_gateway_e2e` restore their builds from the shared cache. A build must match a job's call exactly, because features are resolved per call. Compare the job times before and after.
