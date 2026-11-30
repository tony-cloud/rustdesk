set sh1 to "launchctl unload -w /Library/LaunchDaemons/org.tonycloud.TcDesk_service.plist;"
set sh2 to "/bin/rm /Library/LaunchDaemons/org.tonycloud.TcDesk_service.plist;"
set sh3 to "/bin/rm /Library/LaunchAgents/org.tonycloud.TcDesk_server.plist;"

set sh to sh1 & sh2 & sh3
do shell script sh with prompt "TcDesk wants to unload daemon" with administrator privileges