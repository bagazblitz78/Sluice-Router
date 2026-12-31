# Command line

Every command accepts `-c FILE`, `--set key=value`, `-o json`, `-q`, and `-v`. `sluice COMMAND --help` gives details.

`key`, `budget show`, `usage`, `cost`, and `route` read the local configuration and database, so they work without a running gateway. Set `SLUICE_ADMIN_KEY` to use the management API instead, for example on another machine with `--url`. The remaining commands always use the API and need that key.

| Exit code | Meaning |
| --- | --- |
| 0 | Success |
| 1 | Failure |
| 2 | Wrong usage |
| 3 | Invalid configuration |
| 4 | Gateway unreachable |
| 5 | Not permitted |
| 6 | Not found |
| 7 | A check failed |

Shell completions: `sluice completions bash > ~/.local/share/bash-completion/completions/sluice`.

`sluice model benchmark` and `POST /models/benchmark` send real, billable requests. `sluice benchmark` and `sluice chaos test` use only a local mock.

## Commands

```text
  init         Create a configuration, a database, and the first admin key
  serve        Run the gateway in the foreground
  version      
  status       Health and activity of the running gateway
  doctor       Diagnose configuration, storage, and connectivity. Spends nothing
  config       
  provider     
  model        
  route        Explain routing without calling any provider
  key          Manage API keys. Uses the local database unless an admin key is given
  budget       
  usage        
  cost         
  cache        
  circuit      
  mcp          
  trace        
  audit        
  replay       Re-run a captured request's routing. Never contacts providers or tools
  benchmark    Load-test this build against a local mock provider
  chaos        
  database     
  completions  Print a shell completion script
  help         Print this message or the help of the given subcommand(s)

sluice config
  validate  
  show      Effective configuration after environment overrides, secrets masked
  reload    
  history   
  rollback  

sluice provider
  list      
  add       Append a provider to the configuration file
  test      
  enable    
  disable   
  discover  

sluice model
  list       
  inspect    
  refresh    Rediscover models from every enabled provider
  enable     
  disable    
  benchmark  Measure a real model. Sends billable requests

sluice route
  test      
  explain   Explain one Chat Completions request body
  simulate  Route every request in a JSON array or JSON Lines file

sluice key
  create  
  list    
  revoke  
  rotate  
  hash    Hash a key read from stdin, for [[static_keys]]

sluice budget
  show         
  set          
  delete       
  freeze       
  unfreeze     
  reconcile    List unresolved charges, or settle one
  adopt-redis  Accept Redis state after data loss

sluice usage
  today   
  month   
  export  

sluice cost
  report  

sluice cache
  stats  
  clear  

sluice circuit
  list   
  reset  

sluice mcp
  list       
  inspect    
  approvals  
  approve    
  reject     
  accept     Accept a changed tool schema after reviewing it

sluice trace
  list     
  inspect  

sluice audit
  list    
  verify  

sluice chaos
  test  Inject faults into a private gateway instance and check invariants

sluice database
  migrate  
  backup   Consistent online copy
  restore  Replace the database. The gateway must be stopped; the old file is kept

```
