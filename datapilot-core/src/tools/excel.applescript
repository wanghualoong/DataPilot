on splitText(t, d)
	set AppleScript's text item delimiters to d
	set r to text items of t
	set AppleScript's text item delimiters to ""
	return r
end splitText
on toTsv(v)
	if class of v is not list then return v as text
	set vOut to {}
	repeat with r in v
		set vRow to contents of r
		if class of vRow is list then
			set AppleScript's text item delimiters to tab
			set end of vOut to vRow as text
		else
			set end of vOut to vRow as text
		end if
	end repeat
	set AppleScript's text item delimiters to linefeed
	set s to vOut as text
	set AppleScript's text item delimiters to ""
	return s
end toTsv
on rgbList(s)
	set vParts to my splitText(s, ",")
	return {(item 1 of vParts) as integer, (item 2 of vParts) as integer, (item 3 of vParts) as integer}
end rgbList
on joinNames(xs)
	set vOut to {}
	repeat with x in xs
		set end of vOut to (name of x) as text
	end repeat
	set AppleScript's text item delimiters to tab
	set s to vOut as text
	set AppleScript's text item delimiters to ""
	return s
end joinNames
on run argv
	set {vOp, vBook, vSheet, vAddr, vData, vFlags, vMax} to argv
	set TB to tab
	set LF to linefeed
	tell application id "com.microsoft.Excel"
		with timeout of 25 seconds
			if vFlags contains "new" then
				set wb to make new workbook
			else if vBook is "" then
				if (count of workbooks) is 0 then error "NO_WORKBOOK" number 9001
				set wb to active workbook
			else
				try
					set wb to workbook vBook
				on error
					error "NO_SUCH_WORKBOOK" & TB & my joinNames(workbooks) number 9002
				end try
			end if
			if vSheet is "" then
				set ws to active sheet of wb
			else
				try
					set ws to worksheet vSheet of wb
				on error
					error "NO_SUCH_SHEET" & TB & my joinNames(worksheets of wb) number 9003
				end try
			end if
			set vHead to (name of wb) & TB & (name of ws) & TB & my joinNames(worksheets of wb) & LF & my joinNames(workbooks)
			if vOp is "format" then
				set vTarget to range vAddr of ws
				set vDone to {}
				repeat with l in my splitText(vData, LF)
					set kv to my splitText(contents of l, TB)
					set k to item 1 of kv
					set v to item 2 of kv
					if k is "number_format" then
						set number format of vTarget to v
					else if k is "bold" then
						set bold of font object of vTarget to (v is "1")
					else if k is "fill" then
						if v is "none" then
							set color index of interior object of vTarget to color index none
						else
							set color of interior object of vTarget to my rgbList(v)
						end if
					else if k is "font_color" then
						set color of font object of vTarget to my rgbList(v)
					else if k is "align" then
						if v is "left" then
							set horizontal alignment of vTarget to horizontal align left
						else if v is "center" then
							set horizontal alignment of vTarget to horizontal align center
						else
							set horizontal alignment of vTarget to horizontal align right
						end if
					else if k is "wrap" then
						set wrap text of vTarget to (v is "1")
					else if k is "autofit" then
						autofit (entire column of vTarget)
					else if k is "autofilter" then
						if v is "1" and not (autofilter mode of ws) then autofilter range vTarget
						if v is "0" and (autofilter mode of ws) then set autofilter mode of ws to false
					else if k is "sort" then
						if (item 3 of kv) is "desc" then
							set vOrder to sort descending
						else
							set vOrder to sort ascending
						end if
						if (item 4 of kv) is "1" then
							sort vTarget key1 (range v of ws) order1 vOrder header header yes
						else
							sort vTarget key1 (range v of ws) order1 vOrder header header no
						end if
					else if k is "freeze_rows" then
						activate object ws
						set w to active window
						set freeze panes of w to false
						if (v as integer) > 0 then
							set split column of w to 0
							set split row of w to (v as integer)
							set freeze panes of w to true
						end if
					end if
					set end of vDone to k
				end repeat
				set AppleScript's text item delimiters to ","
				set vDoneText to vDone as text
				set AppleScript's text item delimiters to ""
				return "OK" & LF & (get address vTarget) & LF & vHead & LF & vDoneText
			else if vOp is "write" then
				set vLines to my splitText(vData, LF)
				set vGrid to {}
				set vCols to 1
				repeat with l in vLines
					set vCells to my splitText(contents of l, TB)
					if (count of vCells) > vCols then set vCols to count of vCells
					set end of vGrid to vCells
				end repeat
				set vPadded to {}
				repeat with r in vGrid
					set vRow to contents of r
					repeat while (count of vRow) < vCols
						set end of vRow to ""
					end repeat
					set end of vPadded to vRow
				end repeat
				set vTarget to get resize (range vAddr of ws) row size (count of vPadded) column size vCols
				set vOld to my toTsv(string value of vTarget)
				if vFlags does not contain "overwrite" then
					set vBits to my splitText(vOld, {TB, LF})
					set AppleScript's text item delimiters to ""
					if (vBits as text) is not "" then return "NONEMPTY" & LF & (get address vTarget) & LF & vHead & LF & vOld
				end if
				set formula of vTarget to vPadded
				return "OK" & LF & (get address vTarget) & LF & vHead & LF & my toTsv(string value of vTarget)
			else
				if vAddr is "" then
					set vTarget to used range of ws
				else
					set vTarget to range vAddr of ws
				end if
				set vTotal to count rows of vTarget
				set vCols to count columns of vTarget
				set vFull to (get address vTarget)
				if vTotal > (vMax as integer) then set vTarget to get resize vTarget row size (vMax as integer) column size vCols
				if vFlags contains "formulas" then
					set v to formula of vTarget
				else
					set v to string value of vTarget
				end if
				return "OK" & LF & vFull & TB & vTotal & TB & vCols & LF & vHead & LF & my toTsv(v)
			end if
		end timeout
	end tell
end run
