on run user_uids
    set service_label to "org.tonycloud.TcDesk_service"
    set agent_label to "org.tonycloud.TcDesk_server"
    set service_plist to "/Library/LaunchDaemons/" & service_label & ".plist"
    set agent_plist to "/Library/LaunchAgents/" & agent_label & ".plist"
    set sh to "set -e; stop_job() { if /bin/launchctl print \"$1\" >/dev/null 2>&1; then /bin/launchctl bootout \"$1\" || ! /bin/launchctl print \"$1\" >/dev/null 2>&1; fi; };"
    set sh to sh & "stop_job " & quoted form of ("system/" & service_label) & ";"
    repeat with uid in user_uids
        set sh to sh & "stop_job " & quoted form of ("gui/" & uid & "/" & agent_label) & ";"
        set sh to sh & "stop_job " & quoted form of ("user/" & uid & "/" & agent_label) & ";"
    end repeat
    set sh to sh & "stop_job " & quoted form of ("system/" & agent_label) & ";"
    set sh to sh & "stop_job " & quoted form of ("user/0/" & agent_label) & ";"
    set sh to sh & "asid=$(/bin/launchctl print user/0 2>/dev/null | /usr/bin/awk '/^[[:space:]]*asid = [0-9]+[[:space:]]*$/ {print $3; exit}'); if [ -n \"$asid\" ]; then stop_job \"login/$asid/" & agent_label & "\"; fi;"
    set sh to sh & "/bin/rm -f " & quoted form of service_plist & " " & quoted form of agent_plist
    do shell script sh with prompt "Remove the TcDesk service" with administrator privileges
end run
