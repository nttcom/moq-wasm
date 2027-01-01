local self_relay_id = ARGV[1]
local result = {}
local seen = {}

for i = 1, #KEYS do
    local entries = redis.call('HGETALL', KEYS[i])
    for j = 1, #entries, 2 do
        local relay_id = entries[j]
        local status = entries[j + 1]
        if relay_id ~= self_relay_id and status == 'active' and not seen[relay_id] then
            local relay_info = redis.call('HGETALL', 'relay:' .. relay_id)
            local r_status, r_host, r_port
            for k = 1, #relay_info, 2 do
                if relay_info[k] == 'status' then r_status = relay_info[k + 1]
                elseif relay_info[k] == 'host' then r_host = relay_info[k + 1]
                elseif relay_info[k] == 'port' then r_port = relay_info[k + 1]
                end
            end
            if not (r_host and r_port) then
                redis.call('HDEL', KEYS[i], relay_id)
            elseif r_status == 'active' then
                seen[relay_id] = true
                result[#result + 1] = relay_id
                result[#result + 1] = r_host
                result[#result + 1] = r_port
            end
        end
    end
end

return result
